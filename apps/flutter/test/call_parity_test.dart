import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/surfaces.dart';
import 'package:waddle_flutter/runtime/call_activity.dart';
import 'package:waddle_flutter/runtime/call_lifecycle.dart';
import 'package:waddle_flutter/runtime/call_quality.dart';
import 'package:waddle_flutter/runtime/context.dart';
import 'package:waddle_flutter/runtime/platform_calls.dart';
import 'package:waddle_flutter/runtime/platform_media.dart';
import 'package:waddle_flutter/runtime/session_auth.dart';
import 'package:waddle_flutter/runtime/session_runtime.dart';
import 'package:waddle_flutter/runtime/storage.dart';
import 'package:waddle_flutter/transport/transport.dart';

import 'platform_test_context.dart';

class _MemStorage implements AccountKeyStorage {
  final values = <String, String>{};

  @override
  Future<String?> read(String key) async => values[key];

  @override
  Future<void> write(String key, String? value) async {
    if (value == null) {
      values.remove(key);
    } else {
      values[key] = value;
    }
  }

  @override
  Future<List<String>> keysWithPrefix(String prefix) async => [
    for (final key in values.keys)
      if (key.startsWith(prefix)) key,
  ];
}

class _FakeAuth implements AuthGateway {
  _FakeAuth(this.sessionData);
  final Map<String, dynamic> sessionData;

  @override
  Future<List<Map<String, dynamic>>> providers() async => const [];

  @override
  Future<Map<String, dynamic>> startDevice(String provider) async => const {};

  @override
  Future<Map<String, dynamic>> pollDevice(String deviceCode) async => const {};

  @override
  Future<Map<String, dynamic>?> session(String sessionId) async => sessionData;

  @override
  Future<void> logout(String sessionId) async {}
}

class _FakeTransport implements RustTransport {
  final _events = StreamController<Map<String, dynamic>>.broadcast();
  Future<dynamic> Function(String, Map<String, dynamic>)? handler;

  @override
  Stream<Map<String, dynamic>> get events => _events.stream;

  void push(Map<String, dynamic> event) {
    if (!_events.isClosed) _events.add(event);
  }

  @override
  Future<dynamic> rpc(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    if (handler != null) {
      final result = await handler!(method, args);
      if (method == 'connect') {
        Future.microtask(() => push({'type': 'connected', 'data': {}}));
      }
      return result;
    }
    if (method == 'connect') {
      Future.microtask(() => push({'type': 'connected', 'data': {}}));
    }
    return null;
  }

  @override
  Future<void> close() => _events.close();
}

class _ScriptedCallMedia extends CallMedia {
  String state = 'idle';
  String? error;
  bool mic = false;
  bool cam = false;
  Object? micError;
  Object? camError;
  MicrophoneFilter filter = MicrophoneFilter.off;

  @override
  Map<String, dynamic> get snapshot => {
    'mediaState': state,
    'microphoneEnabled': mic,
    'cameraEnabled': cam,
    if (error != null) 'error': error,
  };

  void emit({String? nextState, String? nextError}) {
    if (nextState != null) state = nextState;
    error = nextError;
    notifyListeners();
  }

  @override
  Future<void> connect(
    Map<String, dynamic> join,
    bool video,
    List<Map<String, dynamic>> iceServices,
  ) async {
    state = 'connected';
    mic = true;
    cam = video;
    notifyListeners();
  }

  @override
  Future<void> disconnect() async {
    state = 'idle';
    mic = false;
    cam = false;
    error = null;
    notifyListeners();
  }

  @override
  Future<void> microphone(bool enabled) async {
    if (micError != null) throw micError!;
    mic = enabled;
    notifyListeners();
  }

  @override
  Future<void> camera(bool enabled) async {
    if (camError != null) throw camError!;
    cam = enabled;
    notifyListeners();
  }

  @override
  void prepareMicrophoneFilter(MicrophoneFilter value) => filter = value;

  @override
  Future<void> setMicrophoneFilter(MicrophoneFilter value) async {
    filter = value;
  }

  @override
  Future<void> speaker(bool enabled) async {}

  @override
  Future<void> flipCamera() async {}

  @override
  Future<void> setPlaybackVolume(String sid, double gain) async {}

  @override
  Future<void> changeBackground(String name, Uint8List? bytes) async {}

  @override
  Future<List<Map<String, dynamic>>> devices() async => const [];

  @override
  Future<void> selectDevice(String kind, String id) async {}

  @override
  Future<void> screenShare(bool enabled) async {}

  @override
  Widget buildVideo(BuildContext context, {bool local = false}) =>
      const SizedBox();
}

Map<String, dynamic> _grant([String room = 'fixture']) {
  String token(Map<String, dynamic> payload) =>
      'hdr.${base64Url.encode(utf8.encode(jsonEncode(payload))).replaceAll('=', '')}.sig';
  return {
    'url': 'wss://media.example.test',
    'room': room,
    'identity': 'alice@example.test/flutter-1',
    'token': token({
      'video': {'roomJoin': true, 'room': room},
      'sub': 'alice@example.test/flutter-1',
    }),
  };
}

Future<void> _settle([int count = 6]) async {
  for (var i = 0; i < count; i++) {
    await Future<void>.delayed(Duration.zero);
  }
}

void main() {
  group('CallActivityManager', () {
    test(
      'saves existing activity, publishes In a call, and restores',
      () async {
        final rpcs = <Map<String, dynamic>>[];
        final manager = CallActivityManager((method, [args = const {}]) async {
          rpcs.add({'method': method, 'args': Map<String, dynamic>.from(args)});
          if (method == 'fetch_own_activity') {
            return {
              'general': 'working',
              'specific': 'writing',
              'text': 'Coding',
              'lang': 'en',
            };
          }
          return true;
        });

        await manager.enterCall();
        expect(manager.isActive, isTrue);
        expect(rpcs, [
          {'method': 'fetch_own_activity', 'args': <String, dynamic>{}},
          {
            'method': 'publish_activity',
            'args': {
              'general': 'talking',
              'specific': 'on_the_phone',
              'text': 'In a call',
            },
          },
        ]);

        await manager.leaveCall();
        expect(manager.isActive, isFalse);
        expect(rpcs.last, {
          'method': 'publish_activity',
          'args': {
            'general': 'working',
            'specific': 'writing',
            'text': 'Coding',
            'lang': 'en',
          },
        });
      },
    );

    test('retracts when no prior activity or prior was In a call', () async {
      final rpcs = <Map<String, dynamic>>[];
      var fetched = <String, dynamic>{
        'general': 'talking',
        'specific': 'on_the_phone',
        'text': 'In a call',
      };
      final manager = CallActivityManager((method, [args = const {}]) async {
        rpcs.add({'method': method, 'args': Map<String, dynamic>.from(args)});
        if (method == 'fetch_own_activity') return fetched;
        return true;
      });

      await manager.enterCall();
      await manager.leaveCall();
      expect(rpcs.last, {
        'method': 'retract_activity',
        'args': <String, dynamic>{},
      });

      fetched = {};
      rpcs.clear();
      await manager.enterCall();
      await manager.leaveCall();
      expect(rpcs.last, {
        'method': 'retract_activity',
        'args': <String, dynamic>{},
      });
    });

    test('tolerates best-effort RPC errors cleanly', () async {
      final manager = CallActivityManager((method, [args = const {}]) async {
        throw StateError('unsupported $method');
      });
      await manager.enterCall();
      expect(manager.isActive, isTrue);
      await manager.leaveCall();
      expect(manager.isActive, isFalse);
    });
  });

  group('CallLifecycleTracker', () {
    test(
      'reports snake-case duration and reconnect buckets at most once',
      () async {
        final reports = <Map<String, dynamic>>[];
        var current = DateTime.utc(2026, 12, 10, 12, 0, 0);
        final tracker = CallLifecycleTracker((method, [args = const {}]) async {
          if (method == 'report_call_lifecycle') {
            reports.add(Map<String, dynamic>.from(args['report'] as Map));
          }
          return true;
        }, now: () => current);

        Future<Map<String, dynamic>> runCase({
          required bool group,
          Duration? duration,
          int reconnects = 0,
          required String endReason,
          String? setupOutcome,
        }) async {
          tracker.start(group: group);
          expect(tracker.isTracking, isTrue);
          if (duration != null) {
            tracker.markAccepted();
            current = current.add(duration);
          }
          for (var i = 0; i < reconnects; i++) {
            tracker.recordReconnect();
          }
          await tracker.finish(
            endReason: endReason,
            setupOutcome: setupOutcome,
          );
          await tracker.finish(
            endReason: 'error',
          ); // Must be ignored (at-most-once).
          expect(tracker.isTracking, isFalse);
          return reports.last;
        }

        expect(
          await runCase(
            group: false,
            endReason: 'hangup',
            setupOutcome: 'declined',
          ),
          {
            'kind': 'dm',
            'setup_outcome': 'declined',
            'end_reason': 'hangup',
            'duration': 'none',
            'reconnects': 'none',
          },
        );
        expect(
          await runCase(
            group: true,
            duration: const Duration(seconds: 42),
            reconnects: 1,
            endReason: 'peer_left',
          ),
          {
            'kind': 'muc',
            'setup_outcome': 'accepted',
            'end_reason': 'peer_left',
            'duration': 'under_one_minute',
            'reconnects': 'once',
          },
        );
        expect(
          await runCase(
            group: false,
            duration: const Duration(minutes: 5),
            reconnects: 2,
            endReason: 'reconnect_exhausted',
          ),
          {
            'kind': 'dm',
            'setup_outcome': 'accepted',
            'end_reason': 'reconnect_exhausted',
            'duration': 'one_to_ten_minutes',
            'reconnects': 'multiple',
          },
        );
        expect(
          (await runCase(
            group: true,
            duration: const Duration(minutes: 30),
            endReason: 'hangup',
          ))['duration'],
          'ten_to_sixty_minutes',
        );
        expect(
          (await runCase(
            group: false,
            duration: const Duration(minutes: 65),
            endReason: 'hangup',
          ))['duration'],
          'over_sixty_minutes',
        );
        expect(reports, hasLength(5));
      },
    );
  });

  group('PlatformCallService parity', () {
    test(
      'discovers room call mixer via room_call_service, then account_services, then fallback',
      () async {
        final context = TestRuntimeContext();
        final media = _ScriptedCallMedia();
        String? roomService = 'mixer-a.example.test';
        String? accountCalls = 'mixer-b.example.test';
        late final PlatformCallService service;
        context.handler = (method, args) async {
          if (method == 'update_muji_presence' && args['preparing'] == true) {
            scheduleMicrotask(() {
              service.onEvent({
                'type': 'presence',
                'data': {
                  'from': '${args['room_jid']}/${args['nick']}',
                  'muji': {'preparing': true, 'active': false},
                },
              });
            });
          }
          if (method == 'room_call_service') return roomService;
          if (method == 'account_services') {
            return accountCalls == null ? {} : {'calls': accountCalls};
          }
          return true;
        };
        service = PlatformCallService(context, media: media);
        addTearDown(service.dispose);

        final call1 = service.invoke('call.start', {
          'jid': 'team@muc.example.test',
          'group': true,
        });
        await _settle();

        final initCall = context.calls.firstWhere(
          (c) => c['method'] == 'send_muji_session_initiate',
        );
        expect(initCall['args']['mixer_jid'], 'mixer-a.example.test');
        final sid = initCall['args']['sid'] as String;

        // Spoofed default domain mixer must be ignored when discovered mixer is trusted.
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'calls.example.test/mixer',
            'sid': sid,
            'kind': 'session-accept',
            'join': _grant('team@muc.example.test'),
          },
        });
        await _settle();
        expect(media.state, 'idle');

        // Discovered mixer accepts the Muji session.
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'mixer-a.example.test/bot',
            'sid': sid,
            'kind': 'session-accept',
            'join': _grant('team@muc.example.test'),
          },
        });
        await call1;
        expect(media.state, 'connected');
        await service.invoke('call.hangup', {'expectedSid': sid});

        // Next room falls back to account_services['calls'].
        roomService = null;
        final call2 = service.invoke('call.start', {
          'jid': 'room2@muc.example.test',
          'group': true,
        });
        await _settle();
        final init2 = context.calls.lastWhere(
          (c) => c['method'] == 'send_muji_session_initiate',
        );
        expect(init2['args']['mixer_jid'], 'mixer-b.example.test');
        final sid2 = init2['args']['sid'] as String;
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'mixer-b.example.test/bot',
            'sid': sid2,
            'kind': 'session-accept',
            'join': _grant('room2@muc.example.test'),
          },
        });
        await call2;
        await service.invoke('call.hangup', {'expectedSid': sid2});

        // Next room falls back to calls.<domain> when both return null.
        accountCalls = null;
        final call3 = service.invoke('call.start', {
          'jid': 'room3@muc.example.test',
          'group': true,
        });
        await _settle();
        final init3 = context.calls.lastWhere(
          (c) => c['method'] == 'send_muji_session_initiate',
        );
        expect(init3['args']['mixer_jid'], 'calls.example.test');
        final sid3 = init3['args']['sid'] as String;
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'calls.example.test/bot',
            'sid': sid3,
            'kind': 'session-accept',
            'join': _grant('room3@muc.example.test'),
          },
        });
        await call3;
        await service.invoke('call.hangup', {'expectedSid': sid3});
      },
    );

    test(
      'counts reconnecting transitions once, classifies and retries mediaIssue, and resets onAccountChanged cleanly',
      () async {
        final context = TestRuntimeContext();
        final media = _ScriptedCallMedia();
        final service = PlatformCallService(context, media: media);
        addTearDown(service.dispose);

        final latest = <Map<String, dynamic>>[];
        final sub = service.events.listen(
          (e) => latest.add(runtimeMap(e['data'])),
        );
        addTearDown(sub.cancel);

        // Ringing -> accept -> active call
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'bob@example.test/phone',
            'sid': 's-retry',
            'kind': {
              'type': 'propose',
              'media': {'audio': true},
            },
          },
        });
        await _settle();
        await service.invoke('call.accept', {'expectedSid': 's-retry'});
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'bob@example.test/phone',
            'sid': 's-retry',
            'kind': 'session-initiate',
            'join': _grant(),
          },
        });
        await _settle();

        // Repeated notifyListeners() in reconnecting must count only 1 reconnect.
        media.emit(nextState: 'reconnecting');
        media.emit(nextState: 'reconnecting');
        media.emit(nextState: 'connected');

        // Microphone permission failure surfaces mediaIssue banner payload.
        media.micError = StateError('Microphone permission denied');
        await expectLater(
          service.invoke('call.microphone', {
            'expectedSid': 's-retry',
            'enabled': true,
          }),
          throwsStateError,
        );
        expect(latest.last['mediaIssue'], {
          'code': 'permission_denied',
          'message':
              'Microphone or camera permission was denied. Grant access and retry.',
          'canRetry': true,
        });

        // Retry media succeeds once permission issue clears.
        media.micError = null;
        await service.invoke('call.retryMedia', {'expectedSid': 's-retry'});
        expect(latest.last.containsKey('mediaIssue'), isFalse);

        // Classify error event from LiveKit media then dismiss it.
        media.emit(nextError: 'Audio device busy');
        expect(latest.last['mediaIssue']['code'], 'device_unavailable');
        await service.invoke('call.dismissMediaIssue', {
          'expectedSid': 's-retry',
        });
        expect(latest.last.containsKey('mediaIssue'), isFalse);

        // Hangup emits lifecycle telemetry with 'once' reconnect.
        await service.invoke('call.hangup', {'expectedSid': 's-retry'});
        final report = context.calls.lastWhere(
          (c) => c['method'] == 'report_call_lifecycle',
        );
        expect(report['args']['report']['reconnects'], 'once');

        // Account switch resets without sending cross-account activity or telemetry RPCs.
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'bob@example.test/phone',
            'sid': 's-acct',
            'kind': {
              'type': 'propose',
              'media': {'audio': true},
            },
          },
        });
        await _settle();
        await service.invoke('call.accept', {'expectedSid': 's-acct'});
        service.onEvent({
          'type': 'call',
          'data': {
            'from': 'bob@example.test/phone',
            'sid': 's-acct',
            'kind': 'session-initiate',
            'join': _grant(),
          },
        });
        await _settle();

        final rpcCountBeforeSwitch = context.calls.length;
        context.generation = 2;
        context.jid = 'carol@example.test';
        context.session = {
          'jid': 'carol@example.test',
          'fullJid': 'carol@example.test/flutter-2',
        };
        service.onAccountChanged();
        await _settle();
        final postSwitchMethods = context.calls
            .skip(rpcCountBeforeSwitch)
            .map((c) => c['method']);
        expect(postSwitchMethods, isEmpty);
      },
    );
  });

  group('SessionRuntime activity and call UI parity', () {
    test(
      'activityChanged updates people and dmPeers in SessionRuntime',
      () async {
        final storage = _MemStorage();
        await storage.write('serverOrigin', 'https://example.test');
        await storage.write('server:https://example.test:session', 'tok-1');
        final transport = _FakeTransport();
        transport.handler = (method, args) async {
          switch (method) {
            case 'discover_topology':
              return {
                'spaces': [
                  {
                    'id': 'eng',
                    'service_jid': 'spaces.example.test',
                    'name': 'Engineering',
                  },
                ],
                'channels': [
                  {
                    'room_jid': 'general@muc.example.test',
                    'name': 'General',
                    'space_id': 'eng',
                    'autojoin': true,
                    'has_left': false,
                  },
                ],
              };
            case 'fetch_inbox':
              return {
                'conversations': [
                  {
                    'partner': 'bob@example.test',
                    'kind': 'direct',
                    'unread': 0,
                    'preview': 'hi',
                    'last_updated': 10,
                  },
                ],
              };
            default:
              return null;
          }
        };
        final auth = _FakeAuth({
          'session_id': 'tok-1',
          'jid': 'alice@example.test',
          'username': 'alice',
          'xmpp_localpart': 'alice',
          'xmpp_websocket_url': 'wss://example.test/ws',
        });
        final homeEvents = <Map<String, dynamic>>[];
        final runtime = SessionRuntime(
          storage: storage,
          auth: auth,
          authForServer: (_) => auth,
          initialServer: Uri.parse('https://example.test'),
          transportFactory: () async => transport,
          platformInvoker: (_, _) async => null,
        );
        addTearDown(runtime.dispose);
        final sub = runtime.events.listen((e) {
          if (e['topic'] == 'home') {
            homeEvents.add(Map<String, dynamic>.from(e['data'] as Map));
          }
        });
        addTearDown(sub.cancel);

        await runtime.start();
        await _settle();

        transport.push({
          'type': 'presence',
          'data': {
            'from': 'general@muc.example.test/Bob',
            'muc_jid': 'bob@example.test/phone',
            'show': 'available',
          },
        });
        transport.push({
          'type': 'activityChanged',
          'data': {
            'jid': 'bob@example.test/phone',
            'activity': {
              'general': 'working',
              'specific': 'in_a_meeting',
              'text': 'In a meeting',
            },
          },
        });
        await _settle();

        final home = homeEvents.last;
        final bobPerson = (home['people'] as List).cast<Map>().firstWhere(
          (p) => p['jid'] == 'bob@example.test',
        );
        final bobDm = (home['dmPeers'] as List).cast<Map>().firstWhere(
          (p) => p['jid'] == 'bob@example.test',
        );
        expect(bobPerson['activity'], {
          'general': 'working',
          'specific': 'in_a_meeting',
          'text': 'In a meeting',
        });
        expect(bobDm['activity'], bobPerson['activity']);
      },
    );

    testWidgets('PeopleScreen displays peer activity subtitle', (tester) async {
      final bridge =
          WaddleBridge(
              events: const Stream.empty(),
              commandInvoker: (_, _) async => null,
            )
            ..acceptEvent({
              'topic': 'session',
              'generation': 1,
              'data': {'jid': 'alice@example.test'},
            })
            ..acceptEvent({
              'topic': 'home',
              'generation': 1,
              'data': {
                'people': [
                  {
                    'jid': 'bob@example.test',
                    'name': 'Bob',
                    'show': 'available',
                    'activity': {
                      'general': 'working',
                      'specific': 'in_a_meeting',
                      'text': 'In a meeting',
                    },
                  },
                ],
              },
            });
      addTearDown(bridge.dispose);

      await tester.pumpWidget(
        MaterialApp(
          home: PeopleScreen(bridge: bridge, onMessage: (_, _) {}),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('available · In a meeting'), findsOneWidget);
    });

    testWidgets(
      'ActiveCallScreen renders media issue banner with Retry and Dismiss commands',
      (tester) async {
        final commands = <Map<String, dynamic>>[];
        final bridge =
            WaddleBridge(
              events: const Stream.empty(),
              commandInvoker: (method, args) async {
                commands.add({
                  'method': method,
                  'args': Map<String, dynamic>.from(args),
                });
                return null;
              },
            )..acceptEvent({
              'topic': 'call',
              'generation': 1,
              'data': {
                'state': 'active',
                'sid': 's-banner',
                'peerJid': 'bob@example.test',
                'microphoneEnabled': true,
                'mediaIssue': {
                  'code': 'permission_denied',
                  'message': 'Microphone permission is blocked.',
                  'canRetry': true,
                },
              },
            });
        addTearDown(bridge.dispose);

        await tester.pumpWidget(
          MaterialApp(home: ActiveCallScreen(bridge: bridge)),
        );
        await tester.pump();
        expect(
          find.byKey(const ValueKey('call-media-issue-banner')),
          findsOneWidget,
        );
        expect(find.text('Microphone permission is blocked.'), findsOneWidget);

        await tester.tap(find.text('Retry'));
        await tester.pump();
        await tester.tap(find.text('Dismiss'));
        await tester.pump();

        expect(commands, [
          {
            'method': 'call.retryMedia',
            'args': {'expectedSid': 's-banner'},
          },
          {
            'method': 'call.dismissMediaIssue',
            'args': {'expectedSid': 's-banner'},
          },
        ]);
      },
    );

    testWidgets(
      'FullCallOverlay auto-fades HUD after 2 seconds and reveals on pointer down',
      (tester) async {
        final bridge =
            WaddleBridge(
              events: const Stream.empty(),
              commandInvoker: (_, _) async => null,
            )..acceptEvent({
              'topic': 'call',
              'generation': 1,
              'data': {'state': 'active', 'sid': 's-full', 'video': true},
            });
        addTearDown(bridge.dispose);

        await tester.pumpWidget(
          MaterialApp(
            home: FullCallOverlay(bridge: bridge, sid: 's-full'),
          ),
        );
        expect(
          tester.widget<AnimatedOpacity>(find.byType(AnimatedOpacity)).opacity,
          1.0,
        );

        await tester.pump(const Duration(seconds: 2));
        await tester.pump();
        expect(
          tester.widget<AnimatedOpacity>(find.byType(AnimatedOpacity)).opacity,
          0.0,
        );

        await tester.tapAt(const Offset(40, 40));
        await tester.pump();
        expect(
          tester.widget<AnimatedOpacity>(find.byType(AnimatedOpacity)).opacity,
          1.0,
        );
      },
    );
  });
}
