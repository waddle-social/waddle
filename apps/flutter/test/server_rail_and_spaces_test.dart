import 'dart:async';

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/app.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/conversation.dart';
import 'package:waddle_flutter/features/remote_communities.dart';
import 'package:waddle_flutter/features/server_rail.dart';
import 'package:waddle_flutter/runtime/session_auth.dart';
import 'package:waddle_flutter/runtime/session_runtime.dart';
import 'package:waddle_flutter/runtime/storage.dart';
import 'package:waddle_flutter/runtime/surfaces_runtime.dart';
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
  final calls = <(String, Map<String, dynamic>)>[];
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
    return null;
  }

  @override
  Future<void> close() => _events.close();
}

Future<void> _pumpMicrotasks() async {
  for (var i = 0; i < 8; i++) {
    await Future<void>.delayed(Duration.zero);
  }
}

void main() {
  test(
    'SessionRuntime resolves spaces, servers, leftRooms, skips left autojoin, and tracks unreachable servers',
    () async {
      final storage = _MemStorage();
      await storage.write('serverOrigin', 'https://example.test');
      await storage.write('server:https://example.test:session', 'tok-1');
      final transport = _FakeTransport();
      transport.handler = (method, args) async => switch (method) {
        'discover_topology' => {
          'spaces': [
            {
              'id': 'eng',
              'service_jid': 'spaces.example.test',
              'name': 'Engineering',
              'description': 'Core builders',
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
            {
              'room_jid': 'retired@muc.example.test',
              'name': 'Retired',
              'space_id': 'eng',
              'autojoin': true,
              'has_left': true,
            },
          ],
        },
        'space_images' => {
          'avatar_url': 'https://cdn.example.test/avatar.png',
          'banner_url': 'https://cdn.example.test/banner.png',
        },
        'followed_spaces' => [
          {
            'address': {'service': 'spaces.remote.test', 'node': 'friends'},
            'name': 'Remote Friends',
            'rooms': [
              {'jid': 'lounge@muc.remote.test', 'name': 'Lounge'},
            ],
          },
        ],
        'server_display_name' =>
          args['domain'] == 'example.test'
              ? 'Example Home'
              : 'Remote Community',
        'is_community_owner' => true,
        'fetch_inbox' => {'conversations': <Map<String, dynamic>>[]},
        'fetch_user_bookmarks' ||
        'fetch_dm_bookmarks' => <Map<String, dynamic>>[],
        _ => null,
      };

      final fakeAuth = _FakeAuth({
        'session_id': 'tok-1',
        'jid': 'alice@example.test',
        'username': 'alice',
        'xmpp_localpart': 'alice',
        'xmpp_websocket_url': 'wss://example.test/ws',
      });
      final events = <Map<String, dynamic>>[];
      final runtime = SessionRuntime(
        storage: storage,
        auth: fakeAuth,
        authForServer: (_) => fakeAuth,
        initialServer: Uri.parse('https://example.test'),
        transportFactory: () async => transport,
        platformInvoker: (_, _) async => null,
      );
      addTearDown(runtime.dispose);
      final sub = runtime.events.listen(events.add);
      addTearDown(sub.cancel);

      await runtime.start();
      await _pumpMicrotasks();

      final joinCalls = transport.calls
          .where((call) => call.$1 == 'join_room')
          .map((call) => call.$2['room_jid'])
          .toList();
      expect(joinCalls, contains('general@muc.example.test'));
      expect(joinCalls, isNot(contains('retired@muc.example.test')));

      Map<String, dynamic> latestHome() =>
          events.lastWhere((e) => e['topic'] == 'home')['data']
              as Map<String, dynamic>;

      final home = latestHome();
      expect(home['homeDomain'], 'example.test');
      final servers = (home['servers'] as List).cast<Map<String, dynamic>>();
      expect(servers.map((s) => s['domain']), ['example.test', 'remote.test']);
      expect(servers.first['name'], 'Example Home');
      expect(servers.first['isHome'], isTrue);
      expect(servers.last['name'], 'Remote Community');

      final spaces = (home['spaces'] as List).cast<Map<String, dynamic>>();
      expect(spaces, hasLength(2));
      final eng = spaces.firstWhere((s) => s['id'] == 'eng');
      expect(eng['avatarUrl'], 'https://cdn.example.test/avatar.png');
      expect(eng['bannerUrl'], 'https://cdn.example.test/banner.png');
      expect(eng['isOwner'], isTrue);
      expect(eng['roomJids'], ['general@muc.example.test']);
      final remoteSpace = spaces.firstWhere((s) => s['id'] == 'friends');
      expect(remoteSpace['remote'], isTrue);
      expect(remoteSpace['isOwner'], isFalse);

      final rooms = (home['rooms'] as List).cast<Map<String, dynamic>>();
      expect(rooms.map((r) => r['jid']), ['general@muc.example.test']);
      final leftRooms = (home['leftRooms'] as List)
          .cast<Map<String, dynamic>>();
      expect(leftRooms.map((r) => r['jid']), ['retired@muc.example.test']);

      runtime.setServerUnreachable('remote.test', true);
      await _pumpMicrotasks();
      expect(
        (latestHome()['servers'] as List)
            .cast<Map<String, dynamic>>()
            .firstWhere((s) => s['domain'] == 'remote.test')['unreachable'],
        isTrue,
      );
      runtime.setServerUnreachable('remote.test', false);
      await _pumpMicrotasks();
      expect(
        (latestHome()['servers'] as List)
            .cast<Map<String, dynamic>>()
            .firstWhere((s) => s['domain'] == 'remote.test')['unreachable'],
        isFalse,
      );
    },
  );

  test(
    'SurfaceRuntime dispatches space image, room link, membership leave/rejoin, and browse reachability RPCs',
    () async {
      final context = TestRuntimeContext();
      context.handler = (method, args) async {
        if (method == 'browse_server' && args['domain'] == 'down.example') {
          throw StateError('Connection refused');
        }
        if (method == 'browse_server') {
          return {
            'domain': args['domain'],
            'spaces': <Map<String, dynamic>>[],
            'loose_rooms': <Map<String, dynamic>>[],
          };
        }
        return <String, dynamic>{};
      };
      final surfaces = SurfaceRuntime(context);
      addTearDown(surfaces.dispose);

      await surfaces.invoke('space.publishImage', {
        'service': 'spaces.example.test',
        'node': 'eng',
        'kind': 'avatar',
        'image': {
          'url': 'https://cdn.example.test/new.png',
          'content_type': 'image/png',
          'bytes': 420,
          'id': 'img-1',
        },
      });
      await surfaces.invoke('space.retractImage', {
        'service': 'spaces.example.test',
        'node': 'eng',
        'kind': 'banner',
      });
      await surfaces.invoke('space.linkRoom', {
        'spacesServiceJid': 'spaces.example.test',
        'spaceNode': 'eng',
        'roomJid': 'general@muc.example.test',
        'name': 'General',
      });
      await surfaces.invoke('space.unlinkRoom', {
        'spacesServiceJid': 'spaces.example.test',
        'spaceNode': 'eng',
        'roomJid': 'general@muc.example.test',
      });
      await surfaces.invoke('room.leaveHome', {
        'jid': 'general@muc.example.test',
        'name': 'General',
      });
      await surfaces.invoke('room.rejoinHome', {
        'jid': 'general@muc.example.test',
        'name': 'General',
      });

      expect(context.calls.map((c) => c['method']), [
        'publish_space_image',
        'retract_space_image',
        'publish_space_link',
        'retract_space_link',
        'set_room_membership',
        'leave_room',
        'set_room_membership',
        'join_room',
      ]);
      expect(context.calls[0]['args'], {
        'service': 'spaces.example.test',
        'node': 'eng',
        'kind': 'avatar',
        'image': {
          'url': 'https://cdn.example.test/new.png',
          'content_type': 'image/png',
          'bytes': 420,
          'id': 'img-1',
        },
      });
      expect(context.calls[4]['args'], {
        'room_jid': 'general@muc.example.test',
        'name': 'General',
        'membership': {'type': 'left'},
      });
      expect(context.calls[6]['args'], {
        'room_jid': 'general@muc.example.test',
        'name': 'General',
        'membership': {'type': 'joined', 'notify_mode': 'on_mention'},
      });

      await expectLater(
        surfaces.invoke('remote.browseServer', {'address': 'down.example'}),
        throwsStateError,
      );
      await surfaces.invoke('remote.browseServer', {'address': 'up.example'});
    },
  );

  testWidgets(
    'Desktop ServerRail switches servers, Space collapses with unread badge, and Rooms you left rejoin from sidebar & directory',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(1280, 860);
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      final calls = <(String, Map<String, dynamic>)>[];
      final bridge = WaddleBridge(
        events: const Stream.empty(),
        commandInvoker: (method, args) async {
          calls.add((method, args));
          return <String, dynamic>{};
        },
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'alice@example.test'},
      });
      bridge.acceptEvent({
        'topic': 'preferences',
        'data': {'serversView': 'one'},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'data': {
          'settled': true,
          'homeDomain': 'example.test',
          'communityName': 'Example Home',
          'servers': [
            {
              'domain': 'example.test',
              'name': 'Example Home',
              'isHome': true,
              'unreachable': false,
              'unread': 4,
            },
            {
              'domain': 'remote.test',
              'name': 'Remote Club',
              'isHome': false,
              'unreachable': true,
              'unread': 3,
            },
          ],
          'spaces': [
            {
              'id': 'eng',
              'serviceJid': 'spaces.example.test',
              'domain': 'example.test',
              'name': 'Engineering',
              'isOwner': true,
              'roomJids': ['eng@muc.example.test'],
              'unread': 4,
            },
            {
              'id': 'social',
              'serviceJid': 'spaces.remote.test',
              'domain': 'remote.test',
              'name': 'Lounge Space',
              'isOwner': false,
              'roomJids': ['club@muc.remote.test'],
              'unread': 3,
            },
          ],
          'rooms': [
            {
              'jid': 'eng@muc.example.test',
              'name': 'Builds',
              'domain': 'example.test',
              'spaceId': 'eng',
              'unread': 4,
            },
            {
              'jid': 'club@muc.remote.test',
              'name': 'Coffee Club',
              'domain': 'remote.test',
              'spaceId': 'social',
              'unread': 3,
            },
          ],
          'leftRooms': [
            {
              'jid': 'archive@muc.example.test',
              'name': 'Old Builds',
              'domain': 'example.test',
            },
          ],
          'dmPeers': const <Map<String, dynamic>>[],
          'people': const <Map<String, dynamic>>[],
        },
      });

      await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
      await tester.pumpAndSettle();

      final sidebar = find.byWidgetPredicate(
        (w) => w is SizedBox && w.width == 280,
      );
      Finder inSidebar(String text) =>
          find.descendant(of: sidebar, matching: find.text(text));

      // Desktop ServerRail renders both servers with unreachable indicator and home space rooms.
      expect(find.byType(ServerRail), findsOneWidget);
      expect(find.byIcon(Icons.warning_amber_rounded), findsOneWidget);
      expect(inSidebar('Engineering'), findsOneWidget);
      expect(inSidebar('Builds'), findsOneWidget);
      expect(inSidebar('Coffee Club'), findsNothing);

      // Collapsing Space hides child rooms from sidebar and displays collapsed Space unread badge.
      await tester.tap(inSidebar('Engineering'));
      await tester.pumpAndSettle();
      expect(inSidebar('Builds'), findsNothing);
      expect(inSidebar('4'), findsWidgets);

      // Owner can open Customize Space editor dialog.
      await tester.tap(find.byTooltip('Customize Space'));
      await tester.pumpAndSettle();
      expect(find.text('Customize Engineering'), findsOneWidget);
      expect(find.text('Linked rooms'), findsOneWidget);
      await tester.tap(find.text('Done'));
      await tester.pumpAndSettle();

      // Expanding Rooms you left and tapping Rejoin triggers room.rejoinHome.
      await tester.tap(inSidebar('Rooms you left (1)'));
      await tester.pumpAndSettle();
      expect(inSidebar('Old Builds'), findsOneWidget);
      await tester.tap(
        find.descendant(of: sidebar, matching: find.text('Rejoin')),
      );
      await tester.pumpAndSettle();
      expect(
        calls.any(
          (c) =>
              c.$1 == 'room.rejoinHome' &&
              c.$2['jid'] == 'archive@muc.example.test',
        ),
        isTrue,
      );

      // Browse all rooms directory also surfaces Rooms you left + Rejoin.
      await tester.tap(find.byTooltip('Browse all rooms'));
      await tester.pumpAndSettle();
      expect(find.text('Rooms you left (1)'), findsNWidgets(2));
      await tester.tap(find.text('Rooms you left (1)').last);
      await tester.pumpAndSettle();
      expect(find.text('Old Builds'), findsNWidgets(2));

      // Switching server on ServerRail shows remote Space and rooms in sidebar.
      await tester.tap(
        find.byTooltip('Remote Club (remote.test) — unreachable'),
      );
      await tester.pumpAndSettle();
      expect(inSidebar('Coffee Club'), findsOneWidget);
      expect(inSidebar('Engineering'), findsNothing);
      expect(inSidebar('Old Builds'), findsNothing);
    },
  );

  testWidgets(
    'together view lists every server with its Spaces and rooms, no rail',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(1280, 860);
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final bridge = WaddleBridge(
        events: const Stream.empty(),
        commandInvoker: (method, args) async => <String, dynamic>{},
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'alice@example.test'},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'data': {
          'settled': true,
          'homeDomain': 'example.test',
          'servers': [
            {'domain': 'example.test', 'name': 'Example Home', 'unread': 0},
            {'domain': 'remote.test', 'name': 'remote.test', 'unread': 0},
          ],
          'spaces': [
            {
              'id': 'eng',
              'serviceJid': 'spaces.example.test',
              'domain': 'example.test',
              'name': 'Engineering',
              'roomJids': ['eng@muc.example.test'],
            },
          ],
          'rooms': [
            {
              'jid': 'eng@muc.example.test',
              'name': 'Builds',
              'domain': 'example.test',
            },
            {
              'jid': 'misc@muc.example.test',
              'name': 'Misc',
              'domain': 'example.test',
            },
            {
              'jid': 'club@muc.remote.test',
              'name': 'Coffee Club',
              'domain': 'remote.test',
            },
          ],
          'dmPeers': const <Map<String, dynamic>>[],
          'people': const <Map<String, dynamic>>[],
        },
      });
      await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
      await tester.pumpAndSettle();
      final sidebar = find.byWidgetPredicate(
        (w) => w is SizedBox && w.width == 280,
      );
      Finder inSidebar(String text) =>
          find.descendant(of: sidebar, matching: find.text(text));
      expect(find.byType(ServerRail), findsNothing);
      expect(inSidebar('Example Home'), findsWidgets);
      expect(inSidebar('remote.test'), findsOneWidget);
      expect(inSidebar('Engineering'), findsOneWidget);
      expect(inSidebar('Builds'), findsOneWidget);
      expect(inSidebar('Other rooms'), findsOneWidget);
      expect(inSidebar('Misc'), findsOneWidget);
      expect(inSidebar('Coffee Club'), findsOneWidget);
    },
  );

  testWidgets(
    'CompactServerSwitcher renders Elsewhere badge and switches servers',
    (tester) async {
      String? selected = 'example.test';
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: CompactServerSwitcher(
              servers: const [
                {
                  'domain': 'example.test',
                  'name': 'Home Server',
                  'unread': 1,
                  'unreachable': false,
                },
                {
                  'domain': 'remote.test',
                  'name': 'Remote Server',
                  'unread': 3,
                  'unreachable': true,
                },
              ],
              selectedDomain: selected,
              onSelectServer: (domain) => selected = domain,
            ),
          ),
        ),
      );

      expect(find.text('Home Server'), findsOneWidget);
      expect(find.text('Elsewhere 3'), findsOneWidget);

      await tester.tap(find.text('Home Server'));
      await tester.pumpAndSettle();
      expect(find.text('remote.test · Unreachable'), findsOneWidget);
      await tester.tap(find.text('Remote Server'));
      await tester.pumpAndSettle();
      expect(selected, 'remote.test');
    },
  );

  testWidgets(
    'RemoteCommunitiesScreen exposes server browse actions and ConversationScreen empty state omits # prefix',
    (tester) async {
      final calls = <(String, Map<String, dynamic>)>[];
      final bridge = WaddleBridge(
        events: const Stream.empty(),
        commandInvoker: (method, args) async {
          calls.add((method, args));
          if (method == 'remote.saved') return <Map<String, dynamic>>[];
          if (method == 'remote.lookup') {
            return {
              'kind': 'server',
              'address': 'remote.test',
              'name': 'Remote Server',
              'spaces': [
                {
                  'address': 'remote.test#design',
                  'name': 'Design',
                  'space': {'service': 'spaces.remote.test', 'node': 'design'},
                },
              ],
              'loose_rooms': [
                {'jid': 'watercooler@muc.remote.test', 'name': 'Watercooler'},
              ],
            };
          }
          if (method == 'conversation.open' || method == 'conversation.read') {
            return null;
          }
          return {'message': 'Done'};
        },
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'alice@example.test'},
      });

      await tester.pumpWidget(
        MaterialApp(home: RemoteCommunitiesScreen(bridge: bridge)),
      );
      await tester.pumpAndSettle();

      await tester.enterText(find.byType(TextField), 'remote.test');
      await tester.tap(find.text('Look up address'));
      await tester.pumpAndSettle();

      expect(find.text('Add everything'), findsOneWidget);
      expect(find.text('Remove server'), findsOneWidget);
      expect(find.text('Add Space'), findsOneWidget);
      expect(find.text('Follow'), findsOneWidget);
      expect(find.text('Add room'), findsOneWidget);

      for (final label in [
        'Add everything',
        'Add Space',
        'Follow',
        'Add room',
        'Remove server',
      ]) {
        await tester.tap(find.text(label));
        await tester.pumpAndSettle();
      }
      await tester.tap(find.byTooltip('Sync Space'));
      await tester.pumpAndSettle();

      expect(
        calls.map((c) => c.$1),
        containsAll([
          'remote.addEverything',
          'remote.addSpace',
          'remote.followSpace',
          'remote.addChannel',
          'remote.removeServer',
          'remote.syncSpace',
        ]),
      );

      await tester.pumpWidget(
        MaterialApp(
          home: ConversationScreen(
            bridge: bridge,
            jid: 'general@muc.example.test',
            title: 'General',
            group: true,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('It’s quiet in General'), findsOneWidget);
      expect(find.text('It’s quiet in #General'), findsNothing);
      expect(find.byIcon(Icons.tag_rounded), findsNothing);
      expect(find.byIcon(Icons.chat_bubble_outline_rounded), findsWidgets);
    },
  );
}
