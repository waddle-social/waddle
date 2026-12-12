import 'dart:async';
import 'dart:convert';

import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/login.dart';
import 'package:waddle_flutter/main.dart';
import 'package:waddle_flutter/runtime/account_pool.dart';
import 'package:waddle_flutter/runtime/conversation_runtime.dart';
import 'package:waddle_flutter/runtime/name_cache.dart';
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
  _FakeAuth(this.origin, {required this.sessionsById});
  final String origin;
  final Map<String, Map<String, dynamic>> sessionsById;
  int logoutCalls = 0;

  @override
  Future<List<Map<String, dynamic>>> providers() async => [
    {'id': 'idp', 'display_name': 'Example ID'},
  ];

  @override
  Future<Map<String, dynamic>> startDevice(String provider) async => {
    'device_code': 'dev-1',
    'user_code': 'CODE-1',
    'verification_uri': '$origin/verify',
    'expires_in': 300,
    'interval': 1,
  };

  @override
  Future<Map<String, dynamic>> pollDevice(String deviceCode) async => {
    'status': 'complete',
    'session_id': sessionsById.keys.first,
  };

  @override
  Future<Map<String, dynamic>?> session(String sessionId) async =>
      sessionsById[sessionId];

  @override
  Future<void> logout(String sessionId) async {
    logoutCalls++;
  }
}

class _FakeTransport implements RustTransport {
  final _events = StreamController<Map<String, dynamic>>.broadcast();
  final calls = <(String, Map<String, dynamic>)>[];
  Future<dynamic> Function(String, Map<String, dynamic>)? handler;
  bool closed = false;

  _FakeTransport({this.handler});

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
    calls.add((method, args));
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
    return switch (method) {
      'fetch_inbox' => {'conversations': <Map<String, dynamic>>[]},
      'fetch_user_bookmarks' => <Map<String, dynamic>>[],
      'fetch_dm_bookmarks' => <Map<String, dynamic>>[],
      'is_community_owner' => false,
      'set_presence' => null,
      'join_room' => null,
      _ => null,
    };
  }

  @override
  Future<void> close() async {
    closed = true;
    await _events.close();
  }
}

Future<void> _pumpMicrotasks() async {
  for (var i = 0; i < 6; i++) {
    await Future<void>.delayed(Duration.zero);
  }
}

void main() {
  test(
    'AccountPool connects up to 5 accounts, pauses 6th+, keeps UI order stable, and protects active call from LRU eviction',
    () async {
      final root = _MemStorage();
      final accounts = <Map<String, dynamic>>[];
      for (var i = 1; i <= 6; i++) {
        final origin = 'https://s$i.example';
        final jid = 'user$i@s$i.example';
        final id = AccountPool.accountIdFor(origin, jid);
        final scoped = AccountScopedStorage(root: root, accountId: id);
        await scoped.write('serverOrigin', origin);
        await scoped.write('server:$origin:session', 'tok-$i');
        accounts.add({
          'id': id,
          'origin': origin,
          'jid': jid,
          'username': 'user$i',
          'lastActiveMs': 1000 - i * 10,
        });
      }
      await root.write(
        'pool:accounts',
        jsonEncode({'activeId': accounts.first['id'], 'accounts': accounts}),
      );

      final platformControllers =
          <String, StreamController<Map<String, dynamic>>>{};
      final runtimesByOrigin = <String, SessionRuntime>{};
      final transportsByOrigin = <String, _FakeTransport>{};
      var tick = 2000;

      final pool = AccountPool(
        rootStorage: root,
        now: () => DateTime.fromMillisecondsSinceEpoch(++tick),
        createSlot:
            ({
              required storage,
              required initiallyVisible,
              initialServer,
              onRawEvent,
            }) async {
              final origin =
                  (initialServer ?? HttpAuthGateway.defaultBaseUri).origin;
              final index = RegExp(
                r's(\d)\.example',
              ).firstMatch(origin)!.group(1)!;
              final jid = 'user$index@s$index.example';
              final transport = _FakeTransport();
              transportsByOrigin[origin] = transport;
              final ctrl = StreamController<Map<String, dynamic>>.broadcast();
              platformControllers[origin] = ctrl;
              final rt = SessionRuntime(
                storage: storage,
                auth: _FakeAuth(
                  origin,
                  sessionsById: {
                    'tok-$index': {
                      'session_id': 'tok-$index',
                      'jid': jid,
                      'username': 'user$index',
                      'xmpp_localpart': 'user$index',
                      'xmpp_websocket_url': 'wss://s$index.example/ws',
                    },
                  },
                ),
                authForServer: (uri) => _FakeAuth(
                  uri.origin,
                  sessionsById: {
                    'tok-$index': {
                      'session_id': 'tok-$index',
                      'jid': jid,
                      'username': 'user$index',
                      'xmpp_localpart': 'user$index',
                      'xmpp_websocket_url': 'wss://s$index.example/ws',
                    },
                  },
                ),
                initialServer: initialServer,
                initiallyVisible: initiallyVisible,
                transportFactory: () async => transport,
                platformInvoker: (_, _) async => null,
                rawEventObserver: onRawEvent,
              );
              rt.attachPlatformEvents(ctrl.stream);
              runtimesByOrigin[origin] = rt;
              return AccountPoolSlot(
                runtime: rt,
                disposeExtra: () => ctrl.close(),
              );
            },
      );
      addTearDown(pool.dispose);

      await pool.start();
      await _pumpMicrotasks();

      final firstSnapshot =
          await pool.invoke('session.accounts') as Map<String, dynamic>;
      final list1 = List<Map<String, dynamic>>.from(
        firstSnapshot['accounts'] as List,
      );
      expect(list1.map((e) => e['jid']).toList(), [
        for (var i = 1; i <= 6; i++) 'user$i@s$i.example',
      ]);
      expect(
        list1.where((e) => e['paused'] == true).single['jid'],
        'user6@s6.example',
      );

      // Put user5 in an active call so LRU eviction must skip user5 and evict user4 instead (lowest MRU non-active non-call).
      platformControllers['https://s5.example']!.add({
        'topic': 'call',
        'data': {'state': 'active', 'sid': 'call-5'},
      });
      await _pumpMicrotasks();

      // Single-call-slot guard prevents starting/accepting a call on active user1 while user5 is in a call.
      await expectLater(
        pool.invoke('call.start', {'jid': 'peer@s1.example'}),
        throwsStateError,
      );
      final withCall =
          await pool.invoke('session.accounts') as Map<String, dynamic>;
      expect(
        (withCall['otherAccountCall'] as Map?)?['jid'],
        'user5@s5.example',
      );

      // Switch to 6th account (user6): UI order stays 1..6; user5 remains unpaused because of active call; user4 becomes paused.
      await pool.invoke('account.switch', {'id': accounts[5]['id']});
      await _pumpMicrotasks();
      final afterSwitch =
          await pool.invoke('session.accounts') as Map<String, dynamic>;
      final list2 = List<Map<String, dynamic>>.from(
        afterSwitch['accounts'] as List,
      );
      expect(list2.map((e) => e['jid']).toList(), [
        for (var i = 1; i <= 6; i++) 'user$i@s$i.example',
      ]);
      expect(afterSwitch['activeId'], accounts[5]['id']);
      expect(list2[4]['paused'], false); // user5 in call -> kept
      expect(list2[5]['paused'], false); // user6 active -> resumed
      expect(
        list2[3]['paused'],
        true,
      ); // user4 oldest idle non-active -> paused
    },
  );

  test(
    'AccountPool supports legacy migration, bridge generation isolation, add/cancel/remove',
    () async {
      final root = _MemStorage()
        ..values['session'] = 'tok-a'
        ..values['saved-account:${Uri.encodeComponent('https://two.example')}/${Uri.encodeComponent('bob@two.example')}'] =
            'tok-b';

      final pool = AccountPool(
        rootStorage: root,
        createSlot:
            ({
              required storage,
              required initiallyVisible,
              initialServer,
              onRawEvent,
            }) async {
              final uri = initialServer ?? HttpAuthGateway.defaultBaseUri;
              final auth = _FakeAuth(
                uri.origin,
                sessionsById: uri.origin == 'https://two.example'
                    ? {
                        'tok-b': {
                          'session_id': 'tok-b',
                          'jid': 'bob@two.example',
                          'username': 'Bob',
                          'xmpp_localpart': 'bob',
                          'xmpp_websocket_url': 'wss://two.example/ws',
                        },
                      }
                    : {
                        'tok-a': {
                          'session_id': 'tok-a',
                          'jid': 'alice@waddle.social',
                          'username': 'Alice',
                          'xmpp_localpart': 'alice',
                          'xmpp_websocket_url': 'wss://xmpp.waddle.social/ws',
                        },
                      },
              );
              final rt = SessionRuntime(
                storage: storage,
                auth: auth,
                authForServer: (s) =>
                    _FakeAuth(s.origin, sessionsById: auth.sessionsById),
                initialServer: uri,
                initiallyVisible: initiallyVisible,
                transportFactory: () async => _FakeTransport(),
                platformInvoker: (_, _) async => null,
                rawEventObserver: onRawEvent,
              );
              return AccountPoolSlot(runtime: rt);
            },
      );
      final bridge = WaddleBridge(
        commandInvoker: pool.invoke,
        events: pool.events,
      );
      addTearDown(bridge.dispose);
      addTearDown(pool.dispose);

      await pool.start();
      await _pumpMicrotasks();

      // Legacy keys migrated off root 'session' and 'saved-account:*' into pool registry.
      expect(root.values.containsKey('session'), isFalse);
      expect(
        root.values.keys.where((k) => k.startsWith('saved-account:')),
        isEmpty,
      );
      expect(bridge.session['jid'], 'alice@waddle.social');
      final accounts = List<Map<String, dynamic>>.from(
        bridge.topic('accounts')['accounts'] as List,
      );
      expect(accounts.length, 2);
      expect(bridge.topic('accounts')['saved'], hasLength(1));

      // Entering account.add flips session to signedOut while preserving accounts topic on WaddleBridge.
      final genBeforeAdd = bridge.generation;
      await bridge.invoke('account.add');
      await _pumpMicrotasks();
      expect(bridge.generation, greaterThan(genBeforeAdd));
      expect(bridge.session['state'], 'signedOut');
      expect(bridge.topic('accounts')['adding'], true);

      // Cancel add restores Alice's ready session cleanly.
      await bridge.invoke('account.cancelAdd');
      await _pumpMicrotasks();
      expect(bridge.session['state'], 'ready');
      expect(bridge.session['jid'], 'alice@waddle.social');
      expect(bridge.topic('accounts')['adding'], false);

      // Remove Alice -> switches active account to Bob automatically.
      await bridge.invoke('account.remove', {
        'id': AccountPool.accountIdFor(
          HttpAuthGateway.defaultBaseUri.origin,
          'alice@waddle.social',
        ),
      });
      await _pumpMicrotasks();
      expect(bridge.session['jid'], 'bob@two.example');
      expect((bridge.topic('accounts')['accounts'] as List).length, 1);
    },
  );

  test(
    'SessionRuntime passes followed_spaces_path on connect and resolves XEP-0156 host-meta XRD',
    () async {
      final storage = _MemStorage();
      final connectArgs = <Map<String, dynamic>>[];
      final resolveArgs = <Map<String, dynamic>>[];

      final mockHttp = MockClient((request) async {
        if (request.url.path == '/.well-known/host-meta.json') {
          return http.Response('not found', 404);
        }
        if (request.url.path == '/.well-known/host-meta') {
          return http.Response(
            '<XRD xmlns="http://docs.oasis-open.org/ns/xri/xrd-1.0"><Link rel="urn:xmpp:alt-connections:websocket" href="wss://chat.custom.example/ws"/></XRD>',
            200,
          );
        }
        return http.Response('[]', 200);
      });

      final runtime = SessionRuntime(
        storage: storage,
        auth: _FakeAuth('https://xmpp.waddle.social', sessionsById: {}),
        authForServer: (uri) => _FakeAuth(uri.origin, sessionsById: {}),
        discoveryClient: mockHttp,
        followedSpacesPathForAccount: (origin, bare) async =>
            '/tmp/spaces_${bare.split('@').first}.json',
        platformInvoker: (_, _) async => null,
        transportFactory: () async => _FakeTransport(
          handler: (method, args) async {
            if (method == 'connect') connectArgs.add(args);
            if (method == 'home_server_lookup_start') {
              return {
                'domain': 'custom.example',
                'host_meta_json_url':
                    'https://custom.example/.well-known/host-meta.json',
                'host_meta_xrd_url':
                    'https://custom.example/.well-known/host-meta',
              };
            }
            if (method == 'home_server_lookup_resolve') {
              resolveArgs.add(args);
              return {
                'origin': 'https://chat.custom.example',
                'websocket_url': 'wss://chat.custom.example/ws',
                'source': 'xrd',
              };
            }
            return null;
          },
        ),
      );
      addTearDown(runtime.dispose);

      await runtime.start();
      await _pumpMicrotasks();

      final discovered = await runtime.invoke('session.discoverServer', {
        'input': 'alice@custom.example',
      });
      expect(discovered['origin'], 'https://chat.custom.example');
      expect(resolveArgs.single.containsKey('host_meta_xrd'), isTrue);
      expect(resolveArgs.single.containsKey('host_meta_xml'), isFalse);
      expect(runtime.serverOrigin, 'https://chat.custom.example');
      expect(runtime.session['serverOrigin'], 'https://chat.custom.example');

      // Now sign in and ensure followed_spaces_path reaches Rust connect.
      await storage.write('server:https://chat.custom.example:session', 't-c');
      await runtime.dispose();
      final runtime2 = SessionRuntime(
        storage: _MemStorage()
          ..values['serverOrigin'] = 'https://chat.custom.example'
          ..values['server:https://chat.custom.example:session'] = 't-c',
        auth: _FakeAuth('https://xmpp.waddle.social', sessionsById: {}),
        authForServer: (uri) => _FakeAuth(
          uri.origin,
          sessionsById: {
            't-c': {
              'session_id': 't-c',
              'jid': 'alice@custom.example',
              'username': 'Alice',
              'xmpp_localpart': 'alice',
              'xmpp_websocket_url': 'wss://chat.custom.example/ws',
            },
          },
        ),
        followedSpacesPathForAccount: (origin, bare) async =>
            '/tmp/spaces_${origin.hashCode}_$bare.json',
        platformInvoker: (_, _) async => null,
        transportFactory: () async => _FakeTransport(
          handler: (method, args) async {
            if (method == 'connect') connectArgs.add(args);
            return null;
          },
        ),
      );
      addTearDown(runtime2.dispose);
      await runtime2.start();
      await _pumpMicrotasks();
      expect(
        connectArgs.last['followed_spaces_path'],
        contains('alice@custom.example'),
      );
    },
  );

  test(
    'DisplayNameResolver, MUC 110 attribution priority, and RFC 5122 mentions',
    () async {
      final ctx = TestRuntimeContext()
        ..jid = 'me@home.example'
        ..session['jid'] = 'me@home.example';
      var remoteCalls = 0;
      var searchUsersCalls = 0;
      ctx.handler = (method, args) async {
        switch (method) {
          case 'display_name':
            if (args['jid'] == 'local@home.example') return 'Local Friend';
            return null;
          case 'resolve_remote_name':
            remoteCalls++;
            return {
              'status': 'ok',
              'name': 'Remote Alice',
              'retry_after_ms': 60000,
            };
          case 'xmpp_uri':
            final bare = args['jid'] as String;
            final at = bare.indexOf('@');
            return 'xmpp:${Uri.encodeComponent(bare.substring(0, at))}@${bare.substring(at + 1)}';
          case 'search_users':
            searchUsersCalls++;
            return [
              {'jid': 'me+plus@home.example', 'display_name': 'Plus User'},
            ];
          default:
            return null;
        }
      };

      var updatedCount = 0;
      var currentTime = DateTime(2026, 1, 1);
      final resolver = DisplayNameResolver(
        ctx,
        onUpdated: () => updatedCount++,
        now: () => currentTime,
      );
      expect(await resolver.resolve('local@home.example'), 'Local Friend');
      expect(await resolver.resolve('alice@remote.example'), 'Remote Alice');
      expect(remoteCalls, 1);
      expect(updatedCount, 2);
      // Cached -> no extra RPC call.
      expect(await resolver.resolve('alice@remote.example'), 'Remote Alice');
      expect(remoteCalls, 1);

      // RFC 5122 DM mentions vs home room vs foreign room occupants-only.
      final conv = ConversationRuntime(ctx, names: resolver);
      addTearDown(conv.dispose);

      // Open DM -> allows peer mention without @everyone/@here or search_users.
      await conv.invoke('conversation.open', {
        'viewId': 'dm-1',
        'jid': 'alice@remote.example',
        'group': false,
      });
      final dmHits = List<Map<String, dynamic>>.from(
        await conv.invoke('conversation.mentionSearch', {
              'viewId': 'dm-1',
              'jid': 'alice@remote.example',
              'group': false,
              'query': 'ali',
            })
            as List,
      );
      expect(dmHits.map((e) => e['name']).toList(), ['Remote Alice']);
      expect(dmHits.single['uri'], 'xmpp:alice@remote.example');
      expect(searchUsersCalls, 0);

      // Open home room -> includes @everyone/@here + queries search_users.
      await conv.invoke('conversation.open', {
        'viewId': 'room-home',
        'jid': 'town@rooms.home.example',
        'group': true,
      });
      final homeHits = List<Map<String, dynamic>>.from(
        await conv.invoke('conversation.mentionSearch', {
              'viewId': 'room-home',
              'jid': 'town@rooms.home.example',
              'group': true,
              'query': 'e',
            })
            as List,
      );
      expect(searchUsersCalls, 1);
      expect(homeHits.any((e) => e['name'] == 'everyone'), isTrue);
      expect(
        homeHits.where((e) => e['jid'] == 'me+plus@home.example').single['uri'],
        'xmpp:me%2Bplus@home.example',
      );

      // Open foreign room -> occupants-only, must NOT call search_users.
      await conv.invoke('conversation.open', {
        'viewId': 'room-foreign',
        'jid': 'lobby@conference.other.example',
        'group': true,
      });
      await conv.onEvent({
        'type': 'presence',
        'data': {
          'from': 'lobby@conference.other.example/MyOwnNick',
          'muc_status_codes': [110],
          'muc_jid': 'me@home.example',
        },
      });
      await conv.onEvent({
        'type': 'presence',
        'data': {
          'from': 'lobby@conference.other.example/Bob',
          'muc_jid': 'bob@other.example',
        },
      });
      final foreignHits = List<Map<String, dynamic>>.from(
        await conv.invoke('conversation.mentionSearch', {
              'viewId': 'room-foreign',
              'jid': 'lobby@conference.other.example',
              'group': true,
              'query': 'b',
            })
            as List,
      );
      expect(searchUsersCalls, 1); // foreign room must NOT query home directory
      expect(foreignHits.single['jid'], 'bob@other.example');
      expect(foreignHits.any((e) => e['jid'] == 'me@home.example'), isFalse);
      expect(const SizedBox.shrink(), isA<Widget>());
    },
  );

  test(
    'AccountPool ready command starts pool on fresh launch and recovers from registry read error',
    () async {
      AccountPool makePool(RuntimeStorage storage) => AccountPool(
        rootStorage: storage,
        createSlot:
            ({
              required storage,
              required initiallyVisible,
              initialServer,
              onRawEvent,
            }) async {
              final origin =
                  (initialServer ?? HttpAuthGateway.defaultBaseUri).origin;
              return AccountPoolSlot(
                runtime: SessionRuntime(
                  storage: storage,
                  auth: _FakeAuth(origin, sessionsById: const {}),
                  transportFactory: () async => _FakeTransport(),
                  platformInvoker: (_, _) async => null,
                ),
              );
            },
      );

      final freshPool = makePool(_MemStorage());
      final freshBridge = WaddleBridge(
        commandInvoker: freshPool.invoke,
        events: freshPool.events,
      );
      addTearDown(freshBridge.dispose);
      addTearDown(freshPool.dispose);

      await freshBridge.invoke('ready');
      await _pumpMicrotasks();
      expect(freshBridge.session['state'], 'signedOut');
      await freshBridge.invoke('login.providers');
      await _pumpMicrotasks();
      expect(freshBridge.login['state'], 'providers');

      final flakyPool = makePool(_ThrowOncePoolStorage());
      final flakyBridge = WaddleBridge(
        commandInvoker: flakyPool.invoke,
        events: flakyPool.events,
      );
      addTearDown(flakyBridge.dispose);
      addTearDown(flakyPool.dispose);

      await flakyBridge.invoke('ready');
      await _pumpMicrotasks();
      expect(flakyBridge.session['state'], 'error');

      await flakyBridge.invoke('session.retry');
      await _pumpMicrotasks();
      expect(flakyBridge.session['state'], 'signedOut');

      final logoutPool = makePool(_ThrowOncePoolStorage());
      final logoutBridge = WaddleBridge(
        commandInvoker: logoutPool.invoke,
        events: logoutPool.events,
      );
      addTearDown(logoutBridge.dispose);
      addTearDown(logoutPool.dispose);

      await logoutBridge.invoke('ready');
      await _pumpMicrotasks();
      expect(logoutBridge.session['state'], 'error');

      await logoutBridge.invoke('session.logout');
      await _pumpMicrotasks();
      expect(logoutBridge.session['state'], 'signedOut');

      final corruptRoot = _MemStorage()..values['pool:accounts'] = '{not-json';
      final corruptPool = makePool(corruptRoot);
      final corruptBridge = WaddleBridge(
        commandInvoker: corruptPool.invoke,
        events: corruptPool.events,
      );
      addTearDown(corruptBridge.dispose);
      addTearDown(corruptPool.dispose);

      await corruptBridge.invoke('ready');
      await _pumpMicrotasks();
      expect(corruptBridge.session['state'], 'signedOut');
    },
  );

  testWidgets(
    'WaddleApp invokes ready, exits Checking session., recovers from error, and renders LoginScreen',
    (tester) async {
      final events = StreamController<Map<String, dynamic>>.broadcast();
      addTearDown(events.close);
      final invoked = <String>[];
      final bridge = WaddleBridge(
        events: events.stream,
        commandInvoker: (method, args) async {
          invoked.add(method);
          if (method == 'ready') {
            events.add({
              'topic': 'session',
              'data': {
                'state': 'error',
                'message': 'Could not read the saved account.',
              },
            });
          } else if (method == 'session.retry') {
            events.add({
              'topic': 'session',
              'data': {'state': 'signedOut'},
            });
          } else if (method == 'login.providers') {
            events.add({
              'topic': 'login',
              'data': {
                'state': 'providers',
                'providers': [
                  {'id': 'idp', 'name': 'Example ID'},
                ],
              },
            });
          }
          return null;
        },
      );

      await tester.pumpWidget(WaddleApp(bridge: bridge));
      await tester.pumpAndSettle();

      expect(invoked, contains('ready'));
      expect(find.text('Checking session.'), findsNothing);
      expect(find.text('Couldn’t restore your session'), findsOneWidget);

      await tester.tap(find.text('Try again'));
      await tester.pumpAndSettle();

      expect(
        invoked,
        containsAll(['ready', 'session.retry', 'login.providers']),
      );
      expect(find.byType(LoginScreen), findsOneWidget);
      expect(find.text('Sign in with Example ID'), findsOneWidget);
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );
}

class _ThrowOncePoolStorage extends _MemStorage {
  bool _threw = false;

  @override
  Future<String?> read(String key) async {
    if (!_threw && key == 'pool:accounts') {
      _threw = true;
      throw StateError('storage unavailable');
    }
    return super.read(key);
  }
}
