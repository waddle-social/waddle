import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/app.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/conversation.dart';
import 'package:waddle_flutter/features/conversation_media_widgets.dart';
import 'package:waddle_flutter/features/surfaces.dart';
import 'package:waddle_flutter/runtime/context.dart';
import 'package:waddle_flutter/runtime/conversation_runtime.dart';
import 'package:waddle_flutter/runtime/session_auth.dart';
import 'package:waddle_flutter/runtime/session_runtime.dart';
import 'package:waddle_flutter/runtime/storage.dart';
import 'package:waddle_flutter/runtime/surfaces_runtime.dart';
import 'package:waddle_flutter/transport/transport.dart';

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
    calls.add((method, Map<String, dynamic>.from(args)));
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

class _ConvContext implements RuntimeContext {
  final calls = <(String, Map<String, dynamic>)>[];
  final emissions = <(String, Map<String, dynamic>)>[];
  final timelines = <String, List<Map<String, dynamic>>>{};
  Future<dynamic> Function(String, Map<String, dynamic>)? handler;

  @override
  RustTransport? transport = _FakeTransport();
  @override
  String? jid = 'alice@example.test';
  @override
  int generation = 1;
  @override
  Map<String, dynamic> preferences = {
    'readReceiptsEnabled': true,
    'timeline': 'chat',
  };
  @override
  Map<String, dynamic> session = {
    'jid': 'alice@example.test',
    'xmppLocalpart': 'alice',
  };
  @override
  Map<String, dynamic> persistent = {};

  @override
  void emit(String topic, Map<String, dynamic> data) =>
      emissions.add((topic, data));

  @override
  Future<dynamic> platform(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    calls.add((method, Map.from(args)));
    return null;
  }

  @override
  Future<void> persist() async {
    persistent = jsonDecode(jsonEncode(persistent)) as Map<String, dynamic>;
  }

  @override
  Future<void> refreshHome() async {}

  @override
  Future<dynamic> rpc(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    calls.add((method, Map<String, dynamic>.from(args)));
    if (handler != null) {
      final result = await handler!(method, args);
      if (result != _unhandled) return result;
    }
    switch (method) {
      case 'timeline_reset':
        timelines.clear();
        return {'items': []};
      case 'timeline_snapshot':
        return {'items': timelines[args['conversation_jid']] ?? []};
      case 'timeline_ingest':
        final list = timelines.putIfAbsent(
          args['conversation_jid'] as String,
          () => [],
        );
        for (final msg in runtimeRows(args['messages'])) {
          list.add(msg);
        }
        return {'items': list};
      case 'fetch_room_history':
      case 'fetch_room_thread_history':
      case 'fetch_dm_thread_history':
      case 'fetch_dm_history':
        return {
          'messages': [],
          'is_complete': true,
          'first_id': null,
          'last_id': null,
        };
      case 'fetch_room_pins':
      case 'fetch_direct_message_pins':
        return [];
      default:
        return true;
    }
  }

  Map<String, dynamic> get latestConversation =>
      emissions.lastWhere((e) => e.$1 == 'conversation').$2;
}

const _unhandled = Object();

Future<void> _pumpMicrotasks() async {
  for (var i = 0; i < 8; i++) {
    await Future<void>.delayed(Duration.zero);
  }
}

void main() {
  group('Blocking, Invites, Previews, and Trusted Hosts Runtime', () {
    test(
      'SessionRuntime + SurfaceRuntime manage block list, MUC invitations, link preview, #3621 previews, and trustedMediaHosts',
      () async {
        final storage = _MemStorage();
        await storage.write('serverOrigin', 'https://example.test');
        await storage.write('server:https://example.test:session', 'tok-1');
        final transport = _FakeTransport();
        var joinedRooms = <String>[];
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
            case 'fetch_block_list':
              return ['initial-blocked@evil.test'];
            case 'block_jids':
            case 'unblock_jids':
            case 'unblock_all':
            case 'invite_to_room':
            case 'decline_room_invitation':
              return true;
            case 'join_room':
              joinedRooms.add(args['room_jid'] as String);
              return null;
            case 'lookup_link_preview':
              return {
                'url': args['url'],
                'title': 'Waddle Docs',
                'description': 'XMPP-native collaboration',
              };
            case 'fetch_inbox':
              return {
                'conversations': [
                  {
                    'partner': 'photo-peer@example.test',
                    'kind': 'direct',
                    'unread': 2,
                    'preview': '',
                    'last_updated': 100,
                    'shared_files': [
                      {'name': 'sunset.jpg', 'media_type': 'image/jpeg'},
                    ],
                  },
                ],
              };
            case 'fetch_user_bookmarks':
            case 'fetch_dm_bookmarks':
              return <Map<String, dynamic>>[];
            default:
              return null;
          }
        };

        final fakeAuth = _FakeAuth({
          'session_id': 'tok-1',
          'jid': 'alice@example.test',
          'username': 'alice',
          'xmpp_localpart': 'alice',
          'xmpp_websocket_url': 'wss://example.test/ws',
        });
        final homeEvents = <Map<String, dynamic>>[];
        final prefEvents = <Map<String, dynamic>>[];
        final runtime = SessionRuntime(
          storage: storage,
          auth: fakeAuth,
          authForServer: (_) => fakeAuth,
          initialServer: Uri.parse('https://example.test'),
          transportFactory: () async => transport,
          platformInvoker: (_, _) async => null,
        );
        addTearDown(runtime.dispose);
        final sub = runtime.events.listen((event) {
          if (event['topic'] == 'home') {
            homeEvents.add(Map<String, dynamic>.from(event['data'] as Map));
          } else if (event['topic'] == 'preferences') {
            prefEvents.add(Map<String, dynamic>.from(event['data'] as Map));
          }
        });
        addTearDown(sub.cancel);

        await runtime.start();
        await _pumpMicrotasks();
        final surfaces = SurfaceRuntime(runtime);

        expect(homeEvents.last['blockedJids'], ['initial-blocked@evil.test']);

        // #3621 body-less media inbox preview
        final peers = (homeEvents.last['dmPeers'] as List).cast<Map>();
        final photoPeer = peers.firstWhere(
          (p) => p['jid'] == 'photo-peer@example.test',
        );
        expect(photoPeer['preview'], 'Photo');

        // Blocking commands + live event
        await surfaces.invoke('blocking.block', {'jid': 'troll@evil.test'});
        await _pumpMicrotasks();
        expect(
          homeEvents.last['blockedJids'],
          containsAll(['initial-blocked@evil.test', 'troll@evil.test']),
        );

        await surfaces.invoke('blocking.unblock', {'jid': 'troll@evil.test'});
        await _pumpMicrotasks();
        expect(homeEvents.last['blockedJids'], ['initial-blocked@evil.test']);

        transport.push({
          'type': 'blockListChanged',
          'data': {
            'change': {
              'type': 'blocked',
              'jids': ['live-ban@evil.test'],
            },
          },
        });
        await _pumpMicrotasks();
        expect(homeEvents.last['blockedJids'], contains('live-ban@evil.test'));

        await surfaces.invoke('blocking.unblockAll', {});
        await _pumpMicrotasks();
        expect(homeEvents.last['blockedJids'], isEmpty);

        // Invitations: receive -> decline -> receive -> accept -> send
        transport.push({
          'type': 'mucInvitation',
          'data': {
            'event': {
              'type': 'invited',
              'invitation': {
                'room': 'party@muc.example.test',
                'inviter': 'bob@example.test',
                'reason': 'Join us!',
              },
            },
          },
        });
        await _pumpMicrotasks();
        expect(
          (homeEvents.last['invitations'] as List).map((i) => i['room']),
          contains('party@muc.example.test'),
        );

        await surfaces.invoke('room.declineInvite', {
          'roomJid': 'party@muc.example.test',
          'inviterJid': 'bob@example.test',
        });
        await _pumpMicrotasks();
        expect(homeEvents.last['invitations'], isEmpty);
        expect(
          transport.calls.any((c) => c.$1 == 'decline_room_invitation'),
          isTrue,
        );

        transport.push({
          'type': 'mucInvitation',
          'data': {
            'event': {
              'type': 'invited',
              'invitation': {
                'room': 'design@muc.example.test',
                'inviter': 'carol@example.test',
                'password': 'secret',
              },
            },
          },
        });
        await _pumpMicrotasks();
        await surfaces.invoke('room.acceptInvite', {
          'roomJid': 'design@muc.example.test',
        });
        await _pumpMicrotasks();
        expect(joinedRooms, contains('design@muc.example.test'));
        expect(homeEvents.last['invitations'], isEmpty);

        await surfaces.invoke('room.invite', {
          'jid': 'general@muc.example.test',
          'inviteeJid': 'dave@example.test',
          'reason': 'Welcome',
        });
        expect(
          transport.calls.any(
            (c) =>
                c.$1 == 'invite_to_room' &&
                c.$2['room_jid'] == 'general@muc.example.test' &&
                c.$2['invitee_jid'] == 'dave@example.test',
          ),
          isTrue,
        );

        // Link preview RPC
        final preview = await surfaces.invoke('link.preview', {
          'scopeJid': 'general@muc.example.test',
          'url': 'https://waddle.social/docs',
        });
        expect((preview as Map)['title'], 'Waddle Docs');

        // trustedMediaHosts canonical normalization in preferences.set
        await runtime.invoke('preferences.set', {
          'key': 'trustedMediaHosts',
          'value': ['CDN.Example.COM.', 'invalid..host', 'media.other.org'],
        });
        await _pumpMicrotasks();
        expect(prefEvents.last['trustedMediaHosts'], [
          'cdn.example.com',
          'media.other.org',
        ]);
      },
    );

    test('#3621 messagePreviewText & hasDisplayableMessageContent helpers', () {
      expect(
        SessionRuntime.messagePreviewText({
          'body': '',
          'shared_files': [
            {'media_type': 'image/png'},
          ],
        }),
        'Photo',
      );
      expect(
        SessionRuntime.messagePreviewText({
          'body': '',
          'shared_files': [
            {'media_type': 'video/mp4'},
          ],
        }),
        'Video',
      );
      expect(
        SessionRuntime.messagePreviewText({
          'body': '',
          'shared_files': [
            {'media_type': 'audio/ogg'},
          ],
        }),
        'Audio',
      );
      expect(
        SessionRuntime.messagePreviewText({
          'body': '',
          'shared_files': [
            {'media_type': 'application/pdf', 'name': 'report.pdf'},
          ],
        }),
        'File: report.pdf',
      );
      expect(
        SessionRuntime.hasDisplayableMessageContent({
          'body': '',
          'is_retracted': false,
          'chat_state': 'composing',
        }),
        isFalse,
      );
      expect(
        SessionRuntime.hasDisplayableMessageContent({
          'body': '',
          'shared_files': [
            {'name': 'clip.mp4', 'media_type': 'video/mp4'},
          ],
        }),
        isTrue,
      );
    });
  });

  group(
    'ConversationRuntime password, visitor voice, DM pin, and thread typing',
    () {
      test(
        'handles passwordRequired, joinWithPassword, visitor canSpeak, DM pins, and thread_id chat state',
        () async {
          final ctx = _ConvContext();
          var requirePassword = true;
          ctx.handler = (method, args) async {
            switch (method) {
              case 'join_room':
                if (requirePassword &&
                    (args['password'] as String?)?.isNotEmpty != true) {
                  throw StateError('not-authorized: password required');
                }
                requirePassword = false;
                return null;
              case 'room_pin_permission':
                return 'admins_only';
              case 'pin_direct_message':
              case 'unpin_direct_message':
                return true;
              default:
                return _unhandled;
            }
          };

          final conv = ConversationRuntime(ctx);
          addTearDown(conv.dispose);

          await conv.onEvent({'type': 'connected', 'data': {}});
          await conv.invoke('conversation.open', {
            'jid': 'secret@muc.example.test',
            'group': true,
            'viewId': 'v1',
            'atNewestEdge': true,
          });
          await _pumpMicrotasks();
          expect(ctx.latestConversation['passwordRequired'], isTrue);

          await conv.invoke('conversation.joinWithPassword', {
            'jid': 'secret@muc.example.test',
            'group': true,
            'viewId': 'v1',
            'password': 'open-sesame',
          });
          await _pumpMicrotasks();
          expect(ctx.latestConversation['passwordRequired'], isFalse);

          // Visitor cannot speak
          await conv.onEvent({
            'type': 'presence',
            'data': {
              'from': 'secret@muc.example.test/alice',
              'muc_jid': 'alice@example.test',
              'muc_role': 'visitor',
              'muc_affiliation': 'none',
              'muc_status_codes': [110],
            },
          });
          await _pumpMicrotasks();
          expect(ctx.latestConversation['canSpeak'], isFalse);

          await conv.onEvent({
            'type': 'presence',
            'data': {
              'from': 'secret@muc.example.test/alice',
              'muc_jid': 'alice@example.test',
              'muc_role': 'participant',
              'muc_affiliation': 'member',
              'muc_status_codes': [110],
            },
          });
          await _pumpMicrotasks();
          expect(ctx.latestConversation['canSpeak'], isTrue);

          // Thread typing forwards thread_id from an open visible thread view
          ctx.timelines['secret@muc.example.test'] = [
            {
              'id': 'thread-99',
              'reference_id': 'thread-99',
              'thread': 'thread-root',
              'body': 'Subthread root',
              'own': false,
              'timestamp_ms': 1000,
              'retracted': false,
              'reactions': <Map<String, dynamic>>[],
              'attachments': <Map<String, dynamic>>[],
            },
          ];
          await conv.invoke('conversation.open', {
            'jid': 'secret@muc.example.test',
            'group': true,
            'threadId': 'thread-99',
            'viewId': 'v-thread',
            'atNewestEdge': true,
          });
          await _pumpMicrotasks();
          await conv.invoke('conversation.visibility', {
            'jid': 'secret@muc.example.test',
            'group': true,
            'threadId': 'thread-99',
            'viewId': 'v-thread',
            'visible': true,
          });
          await conv.invoke('conversation.typing', {
            'jid': 'secret@muc.example.test',
            'group': true,
            'threadId': 'thread-99',
            'viewId': 'v-thread',
          });
          final chatStateCall = ctx.calls.lastWhere(
            (c) => c.$1 == 'send_chat_state',
          );
          expect(chatStateCall.$2['thread_id'], 'thread-99');
          expect(chatStateCall.$2['parent_thread_id'], 'thread-root');

          // DM pinning
          ctx.timelines['bob@example.test'] = [
            {
              'id': 'dm-msg-1',
              'origin_id': 'orig-dm-1',
              'message_id': 'dm-msg-1',
              'reference_id': 'dm-msg-1',
              'correction_id': 'dm-msg-1',
              'archive_id': 'dm-msg-1',
              'identity_kind': 'stanza',
              'body': 'Pin me',
              'own': false,
              'timestamp_ms': 1000,
              'retracted': false,
              'reactions': <Map<String, dynamic>>[],
              'attachments': <Map<String, dynamic>>[],
            },
          ];
          await conv.invoke('conversation.open', {
            'jid': 'bob@example.test',
            'group': false,
            'viewId': 'v-dm',
            'atNewestEdge': true,
          });
          await _pumpMicrotasks();
          expect(ctx.latestConversation['canPin'], isTrue);
          await conv.invoke('conversation.pin', {
            'jid': 'bob@example.test',
            'group': false,
            'viewId': 'v-dm',
            'targetId': 'dm-msg-1',
          });
          expect(
            ctx.calls.any(
              (c) =>
                  c.$1 == 'pin_direct_message' &&
                  c.$2['peer_jid'] == 'bob@example.test' &&
                  c.$2['target_stanza_id'] == 'dm-msg-1',
            ),
            isTrue,
          );
          expect(ctx.latestConversation['pinnedIds'], contains('dm-msg-1'));

          await conv.onEvent({
            'type': 'message',
            'data': {
              'from': 'bob@example.test',
              'to': 'alice@example.test',
              'message_type': 'chat',
              'is_muc': false,
              'id': 'pin-evt-1',
              'timestamp': '2026-12-10T10:01:00Z',
              'pin_event': {
                'action': 'unpinned',
                'target_stanza_id': 'dm-msg-1',
              },
            },
          });
          await _pumpMicrotasks();
          expect(
            ctx.latestConversation['pinnedIds'],
            isNot(contains('dm-msg-1')),
          );
        },
      );
    },
  );

  group('Phase 4 UI Widgets', () {
    testWidgets(
      'HomeDashboard invitations Accept/Decline and ProfileScreen/SettingsScreen blocking',
      (tester) async {
        tester.view.physicalSize = const Size(1280, 800);
        tester.view.devicePixelRatio = 1.0;
        addTearDown(tester.view.resetPhysicalSize);
        addTearDown(tester.view.resetDevicePixelRatio);

        final calls = <(String, Map<String, dynamic>)>[];
        final bridge = WaddleBridge(
          events: const Stream.empty(),
          commandInvoker: (method, args) async {
            calls.add((method, Map<String, dynamic>.from(args)));
            if (method == 'profile.load') {
              return {'fullName': 'Bob Test', 'nickname': 'bob'};
            }
            return true;
          },
        );
        addTearDown(bridge.dispose);
        bridge.acceptEvent({
          'topic': 'session',
          'data': {'state': 'ready', 'jid': 'alice@example.test'},
        });
        bridge.acceptEvent({
          'topic': 'connection',
          'data': {'state': 'ready'},
        });
        bridge.acceptEvent({
          'topic': 'home',
          'data': {
            'settled': true,
            'rooms': <Map<String, dynamic>>[],
            'blockedJids': ['spam@evil.test'],
            'invitations': [
              {
                'room': 'party@muc.example.test',
                'name': 'Friday Party',
                'inviter': 'bob@example.test',
                'reason': 'Come say hi',
              },
            ],
          },
        });

        await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
        await tester.pumpAndSettle();

        expect(find.text('Room invitations'), findsOneWidget);
        expect(find.text('Friday Party'), findsOneWidget);

        await tester.tap(find.text('Accept'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) =>
                c.$1 == 'room.acceptInvite' &&
                c.$2['roomJid'] == 'party@muc.example.test',
          ),
          isTrue,
        );

        await tester.tap(find.text('Decline'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) =>
                c.$1 == 'room.declineInvite' &&
                c.$2['roomJid'] == 'party@muc.example.test',
          ),
          isTrue,
        );

        // ProfileScreen non-self Block user -> Unblock user
        await tester.pumpWidget(
          MaterialApp(
            home: ProfileScreen(bridge: bridge, jid: 'carol@evil.test'),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.text('Block user'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) => c.$1 == 'blocking.block' && c.$2['jid'] == 'carol@evil.test',
          ),
          isTrue,
        );

        // SettingsScreen Blocked users list
        await tester.pumpWidget(
          MaterialApp(home: SettingsScreen(bridge: bridge)),
        );
        await tester.pumpAndSettle();
        await tester.scrollUntilVisible(find.text('Unblock all'), 200);
        await tester.pumpAndSettle();
        expect(find.text('Blocked users'), findsOneWidget);
        expect(find.text('spam@evil.test'), findsOneWidget);
        await tester.tap(find.text('Unblock all'));
        await tester.pumpAndSettle();
        expect(calls.any((c) => c.$1 == 'blocking.unblockAll'), isTrue);
      },
    );

    testWidgets(
      'ConversationScreen gates foreign media, opens gallery, checks >20MB files, renders password & visitor states, autocomplete, slash commands, list continuation, and composer preview',
      (tester) async {
        final tinyPng = base64Decode(
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=',
        );
        final calls = <(String, Map<String, dynamic>)>[];
        final bridge = WaddleBridge(
          events: const Stream.empty(),
          commandInvoker: (method, args) async {
            calls.add((method, Map<String, dynamic>.from(args)));
            if (method == 'conversation.fileBytes') {
              return Uint8List.fromList(tinyPng);
            }
            if (method == 'link.preview') {
              return {
                'url': args['url'],
                'title': 'Example Post',
                'description': 'Preview summary',
              };
            }
            return true;
          },
        );
        addTearDown(bridge.dispose);
        bridge.acceptEvent({
          'topic': 'connection',
          'data': {'state': 'ready'},
        });
        bridge.acceptEvent({
          'topic': 'session',
          'data': {'state': 'ready', 'jid': 'alice@waddle.social'},
        });
        bridge.acceptEvent({
          'topic': 'preferences',
          'data': {'trustedMediaHosts': <String>[]},
        });
        bridge.acceptEvent({
          'topic': 'home',
          'data': {
            'rooms': [
              {'jid': 'eng@muc.waddle.social', 'name': 'Engineering'},
            ],
            'people': [
              {
                'jid': 'mallory@evil.test',
                'show': 'chat',
                'activity': {'general': 'talking', 'text': 'In a call'},
              },
            ],
          },
        });
        bridge.acceptEvent({
          'topic': 'conversation',
          'data': {
            'jid': 'mallory@evil.test',
            'group': false,
            'canPin': true,
            'canSpeak': true,
            'messages': [
              {
                'id': 'm1',
                'author': 'Mallory',
                'authorJid': 'mallory@evil.test',
                'body': 'Check this out',
                'timestamp': '2026-12-10T10:00:00Z',
                'files': [
                  {'id': '0', 'name': 'pic.png', 'mimeType': 'image/png'},
                ],
              },
              {
                'id': 'm2',
                'author': 'Mallory',
                'authorJid': 'mallory@evil.test',
                'body': '- First item\n- Second item',
                'timestamp': '2026-12-10T10:01:00Z',
                'files': [
                  {
                    'id': '0',
                    'name': 'huge.zip',
                    'mimeType': 'application/zip',
                    'size': 25 * 1024 * 1024,
                  },
                ],
              },
              {
                'id': 'm3',
                'mine': true,
                'body': 'Rejected msg',
                'failed': true,
                'localId': 'loc-1',
                'rejectionReason': 'Policy violation',
                'timestamp': '2026-12-10T10:02:00Z',
              },
            ],
          },
        });

        await tester.pumpWidget(
          MaterialApp(
            home: ConversationScreen(
              bridge: bridge,
              jid: 'mallory@evil.test',
              title: 'Mallory',
              group: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        // Header shows peer activity
        expect(find.textContaining('In a call'), findsOneWidget);

        // Foreign media withheld behind RemoteMediaGateCard
        expect(find.text('Media from evil.test'), findsOneWidget);
        expect(find.text('Always load from evil.test'), findsOneWidget);

        // Rejected reason displayed inline
        expect(find.text('Not sent · Policy violation'), findsOneWidget);

        // >20 MB DocumentAttachmentCard confirmation dialog
        await tester.tap(find.text('huge.zip'));
        await tester.pumpAndSettle();
        expect(find.text('Download large file?'), findsOneWidget);
        await tester.tap(find.text('Download'));
        await tester.pumpAndSettle();
        expect(calls.any((c) => c.$1 == 'conversation.fileOpen'), isTrue);

        // Allow media for message -> opens VerifiedImage -> tap opens MediaGallery
        await tester.tap(find.text('Load media'));
        await tester.pumpAndSettle();
        expect(find.text('Media from evil.test'), findsNothing);
        await tester.ensureVisible(find.bySemanticsLabel('pic.png').first);
        await tester.pumpAndSettle();
        await tester.tap(find.bySemanticsLabel('pic.png').first);
        await tester.pumpAndSettle();
        expect(find.text('pic.png'), findsOneWidget);
        await tester.tap(find.byTooltip('Close gallery'));
        await tester.pumpAndSettle();

        // Trusted host action persists via preferences.set when re-gated
        bridge.acceptEvent({
          'topic': 'conversation',
          'data': {
            'jid': 'mallory@evil.test',
            'group': false,
            'canPin': true,
            'canSpeak': true,
            'messages': [
              {
                'id': 'm4',
                'author': 'Mallory',
                'authorJid': 'mallory@evil.test',
                'body': '',
                'timestamp': '2026-12-10T10:03:00Z',
                'files': [
                  {'id': '0', 'name': 'photo2.png', 'mimeType': 'image/png'},
                ],
              },
            ],
          },
        });
        await tester.pumpAndSettle();
        await tester.tap(find.text('Always load from evil.test'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) =>
                c.$1 == 'preferences.set' &&
                c.$2['key'] == 'trustedMediaHosts' &&
                (c.$2['value'] as List).contains('evil.test'),
          ),
          isTrue,
        );

        // DM Pin action
        await tester.longPress(find.bySemanticsLabel('photo2.png').first);
        await tester.pumpAndSettle();
        await tester.tap(find.text('Pin'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) => c.$1 == 'conversation.pin' && c.$2['targetId'] == 'm4',
          ),
          isTrue,
        );

        // # Room autocomplete & /shrug execution
        final field = find.byType(TextField);
        await tester.enterText(field, '#eng');
        await tester.pump();
        expect(find.text('#Engineering'), findsOneWidget);
        await tester.tap(find.text('#Engineering'));
        await tester.pump();

        // /shrug slash command transforms body
        await tester.enterText(field, '/shrug hello');
        await tester.pump();
        await tester.tap(find.byTooltip('Send message'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) =>
                c.$1 == 'conversation.send' &&
                c.$2['body'] == r'hello ¯\_(ツ)_/¯',
          ),
          isTrue,
        );

        // Composer link preview (400ms debounce) & dismiss
        await tester.enterText(field, 'Read https://example.com/post');
        await tester.pump(const Duration(milliseconds: 450));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('composer-link-preview')),
          findsOneWidget,
        );
        expect(find.text('Example Post'), findsOneWidget);
        await tester.tap(find.byTooltip('Dismiss preview'));
        await tester.pumpAndSettle();
        expect(
          find.byKey(const ValueKey('composer-link-preview')),
          findsNothing,
        );

        // Plain-text list continuation when newline inserted
        await tester.enterText(field, '- one');
        await tester.pump();
        final editable = tester.widget<TextField>(field).controller!;
        editable.value = const TextEditingValue(
          text: '- one\n',
          selection: TextSelection.collapsed(offset: 6),
        );
        await tester.pump();
        expect(editable.text, '- one\n- ');

        // Room password banner & visitor locked composer
        bridge.acceptEvent({
          'topic': 'conversation',
          'data': {
            'jid': 'secret@muc.waddle.social',
            'group': true,
            'passwordRequired': true,
            'canSpeak': false,
            'messages': const [],
          },
        });
        await tester.pumpWidget(
          MaterialApp(
            home: ConversationScreen(
              key: const ValueKey('secret'),
              bridge: bridge,
              jid: 'secret@muc.waddle.social',
              title: 'Secret',
              group: true,
            ),
          ),
        );
        await tester.pumpAndSettle();
        expect(find.text('This room requires a password'), findsOneWidget);
        expect(find.text("You don't have voice in this room"), findsOneWidget);
        final pwField = find.widgetWithText(TextField, 'Room password');
        await tester.enterText(pwField, 'letmein');
        await tester.tap(find.text('Join room'));
        await tester.pumpAndSettle();
        expect(
          calls.any(
            (c) =>
                c.$1 == 'conversation.joinWithPassword' &&
                c.$2['password'] == 'letmein',
          ),
          isTrue,
        );
      },
    );

    testWidgets(
      'RemoteMediaGateCard invokes load once and always allow callbacks',
      (tester) async {
        var once = false;
        var always = false;
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: RemoteMediaGateCard(
                host: 'remote.chat',
                onAllowOnce: () => once = true,
                onAlwaysAllowHost: () => always = true,
              ),
            ),
          ),
        );
        await tester.tap(find.text('Load media'));
        await tester.tap(find.text('Always load from remote.chat'));
        expect(once, isTrue);
        expect(always, isTrue);
      },
    );

    test(
      'SessionRuntime preserves continuation Map, unwraps link.preview DTO, and routes file pickers to platform',
      () async {
        final storage = _MemStorage();
        await storage.write('serverOrigin', 'https://example.test');
        await storage.write('server:https://example.test:session', 'tok-1');
        final transport = _FakeTransport();
        final platformCalls = <(String, Map<String, dynamic>)>[];
        transport.handler = (method, args) async {
          switch (method) {
            case 'discover_topology':
              return {
                'spaces': const <Map<String, dynamic>>[],
                'channels': const <Map<String, dynamic>>[],
              };
            case 'administered_tenants':
              return ['tenant.example'];
            case 'admin_users_list':
              return {
                'entries': const <Map<String, dynamic>>[],
                'next_cursor': null,
              };
            case 'is_community_owner':
              return false;
            case 'lookup_link_preview':
              return {
                'status': 'ready',
                'preview': {
                  'token': 'prev-tok',
                  'original_url': 'https://waddle.social',
                  'normalized_url': 'https://waddle.social/',
                  'expires_at': '2026-12-31T00:00:00Z',
                  'title': 'Waddle',
                  'description': 'XMPP Chat',
                  'image': {
                    'url': 'https://waddle.social/card.png',
                    'media_type': 'image/png',
                  },
                },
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
          platformInvoker: (method, args) async {
            platformCalls.add((method, args));
            return {'url': 'https://upload.example/pic.png'};
          },
        );
        addTearDown(runtime.dispose);
        final sub = runtime.events.listen((e) {
          if (e['topic'] == 'home') {
            homeEvents.add(Map<String, dynamic>.from(e['data'] as Map));
          }
        });
        addTearDown(sub.cancel);

        await runtime.start();
        await _pumpMicrotasks();

        final adminUsers = runtimeMap(
          await runtime.invoke('admin.users', {
            'tenantDomain': 'tenant.example',
          }),
        );
        expect(adminUsers['users'], isEmpty);

        transport.push({
          'type': 'mucInvitation',
          'data': {
            'event': {
              'type': 'invited',
              'invitation': {
                'room': 'thread-room@muc.example.test',
                'inviter': 'bob@example.test',
                'continuation': {'thread': 't-99'},
              },
            },
          },
        });
        await _pumpMicrotasks();

        final invites = (homeEvents.last['invitations'] as List).cast<Map>();
        expect(invites.single['continuation'], isTrue);
        expect(invites.single['continuationThread'], 't-99');

        final preview = runtimeMap(
          await runtime.invoke('link.preview', {
            'scopeJid': 'general@muc.example.test',
            'url': 'https://waddle.social',
          }),
        );
        expect(preview, {
          'status': 'ready',
          'token': 'prev-tok',
          'url': 'https://waddle.social/',
          'title': 'Waddle',
          'description': 'XMPP Chat',
          'imageUrl': 'https://waddle.social/card.png',
        });

        await runtime.invoke('file.pickFeedPicture', const <String, Object?>{});
        await runtime.invoke(
          'file.pickCameraBackground',
          const <String, Object?>{},
        );
        expect(
          platformCalls.map((e) => e.$1).toList(),
          containsAll(['file.pickFeedPicture', 'file.pickCameraBackground']),
        );
      },
    );
  });
}
