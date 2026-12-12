import 'dart:async';
import 'dart:convert';
import 'dart:io' show Platform;

import 'package:crypto/crypto.dart';
import 'package:dynamic_color/dynamic_color.dart';
// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:path_provider/path_provider.dart';

import 'bridge.dart';
import 'main.dart';
import 'runtime/account_pool.dart';
import 'runtime/context.dart';
import 'runtime/notification_owner.dart';
import 'runtime/notification_service.dart';
import 'runtime/platform_services.dart';
import 'runtime/secure_storage.dart';
import 'runtime/session_auth.dart';
import 'runtime/session_runtime.dart';
import 'transport/transport.dart';

Future<String?> _followedSpacesPath(String serverOrigin, String bareJid) async {
  try {
    final dir = await getApplicationSupportDirectory();
    final digest = sha256
        .convert(utf8.encode('$serverOrigin|$bareJid'))
        .toString()
        .substring(0, 24);
    final sep = Platform.pathSeparator;
    return '${dir.path}${sep}followed_spaces_$digest.json';
  } catch (_) {
    return null;
  }
}

class _PooledRuntimeContext implements RuntimeContext {
  _PooledRuntimeContext(this.pool);
  final AccountPool pool;

  SessionRuntime? get _active => pool.activeRuntime;

  @override
  RustTransport? get transport => _active?.transport;

  @override
  String? get jid => _active?.jid;

  @override
  int get generation => _active?.generation ?? 0;

  @override
  Map<String, dynamic> get preferences => _active?.preferences ?? const {};

  @override
  Map<String, dynamic> get session =>
      _active?.session ?? const {'state': 'loading'};

  @override
  Map<String, dynamic> get persistent => _active?.persistent ?? {};

  @override
  void emit(String topic, Map<String, dynamic> data) =>
      _active?.emit(topic, data);

  @override
  Future<dynamic> rpc(String method, [Map<String, dynamic> args = const {}]) {
    final rt = _active;
    if (rt == null) throw StateError('Sign in first.');
    return rt.rpc(method, args);
  }

  @override
  Future<dynamic> platform(
    String method, [
    Map<String, dynamic> args = const {},
  ]) {
    final rt = _active;
    if (rt == null) throw StateError('Sign in first.');
    return rt.platform(method, args);
  }

  @override
  Future<void> persist() => _active?.persist() ?? Future<void>.value();

  @override
  Future<void> refreshHome() => _active?.refreshHome() ?? Future<void>.value();
}

/// The OS starts this entry point for a notification action when the UI isolate
/// does not exist. Ownership is acquired before restoring an account or socket.
@pragma('vm:entry-point')
Future<void> notificationBootstrap(Map<String, dynamic> event) async {
  WidgetsFlutterBinding.ensureInitialized();
  await bootWaddle(headless: true, initialEvent: event);
}

Future<void> bootWaddle({
  bool headless = false,
  Map<String, dynamic>? initialEvent,
}) async {
  late final AccountPool pool;
  late final NotificationService notifications;
  final platformEvents = StreamController<Map<String, dynamic>>.broadcast();
  final subscriptions = <StreamSubscription<dynamic>>[];
  final navigator = GlobalKey<NavigatorState>();
  Future<void>? closing;
  var ownsRuntime = false;
  WaddleBridge? bridge;

  void effect(FutureOr<void> Function() action) {
    unawaited(
      Future<void>.sync(action).catchError((Object error) {
        pool.activeRuntime?.emit('error', {
          'message': WaddleBridge.describeError(error),
        });
      }),
    );
  }

  Future<void> close() {
    final current = closing;
    if (current != null) return current;
    final attempt = () async {
      await pool.dispose();
      await notifications.dispose();
      for (final subscription in subscriptions) {
        await subscription.cancel();
      }
      await platformEvents.close();
      if (ownsRuntime) {
        await Future<void>.sync(NotificationOwner.release);
        ownsRuntime = false;
      }
    }();
    closing = attempt;
    return attempt.then<void>(
      (_) {},
      onError: (Object error, StackTrace stack) {
        // Keep ownership on failure, but let a later handoff retry the drain.
        if (identical(closing, attempt)) closing = null;
        Error.throwWithStackTrace(error, stack);
      },
    );
  }

  pool = AccountPool(
    rootStorage: const SecureRuntimeStorage(),
    initiallyVisible: !headless,
    onBackgroundMessage: (accountId, accountJid, origin, event) {
      effect(
        () => notifications.notifyBackgroundMessage(
          accountId: accountId,
          accountJid: accountJid,
          serverOrigin: origin,
          rawEvent: event,
        ),
      );
    },
    createSlot:
        ({
          required storage,
          required initiallyVisible,
          initialServer,
          onRawEvent,
        }) async {
          late final SessionRuntime runtime;
          late final PlatformServices platform;
          final slotEvents = StreamController<Map<String, dynamic>>.broadcast();
          final slotSubs = <StreamSubscription<Map<String, dynamic>>>[];

          runtime = SessionRuntime(
            transportFactory: createRustTransport,
            initiallyVisible: initiallyVisible,
            storage: storage,
            auth: HttpAuthGateway(
              baseUri: initialServer ?? HttpAuthGateway.defaultBaseUri,
            ),
            authForServer: (uri) => HttpAuthGateway(baseUri: uri),
            initialServer: initialServer,
            followedSpacesPathForAccount: _followedSpacesPath,
            platformInvoker: (method, args) =>
                method.startsWith('push.') || method == 'app.visibility'
                ? notifications.invoke(method, args)
                : platform.invoke(method, args),
            rawEventObserver: (event) {
              onRawEvent?.call(event);
              effect(() => platform.onEvent(event));
              if (identical(runtime, pool.activeRuntime)) {
                effect(() => notifications.onEvent(event));
              }
            },
            accountChangedObserver: () {
              effect(platform.onAccountChanged);
              if (identical(runtime, pool.activeRuntime)) {
                effect(notifications.onAccountChanged);
              }
            },
          );
          platform = PlatformServices(
            runtime,
            callForeground: (active, video, sid) async {
              await notifications.invoke('push.callForeground', {
                'active': active,
                'video': video,
                'sid': sid,
              });
            },
          );
          slotSubs.add(
            platform.events.listen((event) {
              slotEvents.add(event);
              if (event['topic'] == 'call' &&
                  identical(runtime, pool.activeRuntime)) {
                effect(
                  () => notifications.invoke('push.callState', {
                    ...runtimeMap(event['data']),
                    'generation': event['generation'],
                  }),
                );
              }
            }),
          );
          slotSubs.add(
            notifications.events.listen((event) {
              if (identical(runtime, pool.activeRuntime)) {
                slotEvents.add(event);
              }
            }),
          );
          runtime.attachPlatformEvents(slotEvents.stream);

          return AccountPoolSlot(
            runtime: runtime,
            buildCallVideo: (context, local) =>
                platform.buildCallVideo(context, local: local),
            disposeExtra: () async {
              for (final sub in slotSubs) {
                await sub.cancel();
              }
              await platform.dispose();
              await slotEvents.close();
            },
          );
        },
  );

  final notificationContext = _PooledRuntimeContext(pool);
  notifications = NotificationService(
    notificationContext,
    initiallyVisible:
        !headless ||
        WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed,
    isConnected: () => pool.activeRuntime?.isConnected == true,
    onSwitchAccount: (accountId) => pool.switchAccount(accountId),
    callAction: (action, sid) {
      final rt = pool.activeRuntime;
      if (rt == null) return Future<void>.value();
      return rt.withConnectionDemand(
        () => rt.platform(action == 'answer' ? 'call.accept' : 'call.decline', {
          'expectedSid': sid,
        }),
      );
    },
    reply:
        ({
          required String jid,
          required bool group,
          required String body,
          String? threadId,
        }) {
          final rt = pool.activeRuntime;
          if (rt == null) {
            return Future<void>.error(StateError('Sign in first.'));
          }
          return rt.withConnectionDemand(
            () => rt.conversations.notificationReply(
              jid: jid,
              group: group,
              body: body,
              threadId: threadId,
              waitForConnection: true,
            ),
            waitForConnection: false,
          );
        },
    selectDistributor: (choices) async {
      final context = navigator.currentContext;
      if (context == null) return null;
      return showModalBottomSheet<String>(
        context: context,
        showDragHandle: true,
        builder: (context) => SafeArea(
          child: ListView(
            shrinkWrap: true,
            children: [
              const ListTile(title: Text('Choose a push distributor')),
              for (final choice in choices)
                ListTile(
                  title: Text(choice),
                  onTap: () => Navigator.pop(context, choice),
                ),
            ],
          ),
        ),
      );
    },
  );

  try {
    ownsRuntime = await NotificationOwner.acquire(
      headless: headless,
      onEvent: notifications.handleOwnerEvent,
      onRetire: close,
    );
    if (!ownsRuntime) {
      // UnifiedPush can create a short-lived engine while the UI engine already
      // owns the account. Forward its platform callbacks without restoring Rust.
      await close();
      if (!headless) {
        throw StateError('The application is already active.');
      }
      if (initialEvent != null) {
        await Future<void>.sync(() => NotificationOwner.deliver(initialEvent));
      } else {
        await initializeNotificationForwarder();
      }
      return;
    }

    await Future<void>.sync(
      () => NotificationOwner.configureBootstrap(notificationBootstrap),
    );
    subscriptions.add(notifications.events.listen(platformEvents.add));
    subscriptions.add(
      pool.activeRuntimeChanges.listen((_) {
        notifications.onAccountChanged();
      }),
    );
    bridge = WaddleBridge(
      commandInvoker: (method, args) async {
        final runtime = pool.activeRuntime;
        if ((method == 'session.logout' ||
                method == 'session.park' ||
                method == 'account.remove') &&
            runtime != null) {
          final captured = runtime.generation;
          // Retire the old endpoint before the transport releases its account.
          try {
            await notifications
                .invoke('push.retire', const {})
                .timeout(const Duration(seconds: 3));
          } catch (_) {
            // Account generation invalidation also rejects any late callback.
          }
          if (pool.activeRuntime != null &&
              pool.activeRuntime!.generation != captured &&
              method != 'account.remove') {
            return null;
          }
        }
        final result = await pool.invoke(method, args);
        if (method == 'preferences.set' &&
            {
              'notificationsEnabled',
              'messageSoundsEnabled',
              'stayConnected',
            }.contains(args['key'])) {
          await notifications.invoke('push.reconcile', const {});
        }
        return result;
      },
      events: pool.events,
      onDispose: () => effect(close),
      callVideoBuilder: (context, local) =>
          pool.buildCallVideo(context, local: local),
    );

    await notifications.initialize();
    runApp(
      _RuntimeVisibility(
        initiallyVisible: !headless,
        onDispose: () => effect(close),
        onVisibility: (visible) => effect(() async {
          // Set notification visibility before retiring a hidden stream, so a
          // push arriving during its close cannot be suppressed as foreground.
          final notice = notifications.invoke('app.visibility', {
            'visible': visible,
          });
          final demand = pool.onVisibility(visible);
          await Future.wait<dynamic>([notice, demand]);
        }),
        child: DynamicColorBuilder(
          builder: (light, dark) => WaddleApp(
            bridge: bridge!,
            navigatorKey: navigator,
            wallpaperLight: light,
            wallpaperDark: dark,
          ),
        ),
      ),
    );
    if (headless) {
      await pool.start();
      if (initialEvent != null) {
        await notifications.handleOwnerEvent(initialEvent);
      }
    } else {
      unawaited(pool.start());
    }
  } catch (_) {
    bridge?.dispose();
    await close();
    rethrow;
  }
}

class _RuntimeVisibility extends StatefulWidget {
  const _RuntimeVisibility({
    required this.child,
    required this.onVisibility,
    required this.onDispose,
    required this.initiallyVisible,
  });
  final Widget child;
  final ValueChanged<bool> onVisibility;
  final VoidCallback onDispose;
  final bool initiallyVisible;

  @override
  State<_RuntimeVisibility> createState() => _RuntimeVisibilityState();
}

class _RuntimeVisibilityState extends State<_RuntimeVisibility>
    with WidgetsBindingObserver {
  late bool _showUI;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _showUI =
        widget.initiallyVisible ||
        WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed;
    widget.onVisibility(_showUI);
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.resumed && !_showUI) {
      setState(() => _showUI = true);
    }
    widget.onVisibility(state == AppLifecycleState.resumed);
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    widget.onDispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) =>
      _showUI ? widget.child : const SizedBox.shrink();
}
