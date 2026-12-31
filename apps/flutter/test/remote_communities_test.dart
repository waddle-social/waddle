import 'dart:async';

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/remote_communities.dart';
import 'package:waddle_flutter/runtime/context.dart';
import 'package:waddle_flutter/runtime/surfaces_runtime.dart';

import 'platform_test_context.dart';

void main() {
  const address = 'xmpp:spaces.other.test?;node=music';
  const room = 'stage@muc.other.test';
  testWidgets(
    'nested remote entries require independent lookup and explicit room admission',
    (tester) async {
      final calls = <String>[];
      final bridge = WaddleBridge(
        events: const Stream.empty(),
        commandInvoker: (method, args) async {
          calls.add(method);
          if (method == 'remote.saved') return [];
          if (method == 'remote.lookup' && args['address'] == address) {
            return {
              'kind': 'space',
              'address': address,
              'name': 'Music',
              'entries': [
                {'address': room, 'name': 'Stage'},
              ],
            };
          }
          if (method == 'remote.lookup' && args['address'] == room) {
            return {
              'kind': 'room',
              'address': room,
              'name': 'Stage',
              'entries': [],
            };
          }
          if (method == 'remote.join') {
            return {'joined': true, 'message': 'Joined the room.'};
          }
          throw StateError(method);
        },
      );
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(home: RemoteCommunitiesScreen(bridge: bridge)),
      );
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField), address);
      await tester.tap(find.text('Look up address'));
      await tester.pumpAndSettle();
      expect(find.text('Follow Space'), findsOneWidget);
      await tester.tap(find.text('Stage'));
      await tester.pumpAndSettle();
      expect(
        calls,
        orderedEquals(['remote.saved', 'remote.lookup', 'remote.lookup']),
      );
      await tester.tap(find.text('Join room'));
      await tester.pumpAndSettle();
      expect(find.text('Open conversation'), findsOneWidget);
      expect(calls, contains('remote.join'));
    },
  );

  test(
    'lookup uses browse_server and follow_space records membership without joining rooms unless asked',
    () async {
      final ctx = TestRuntimeContext();
      final controller = SurfaceRuntime(ctx);
      addTearDown(controller.dispose);
      ctx.handler = (method, args) async {
        switch (method) {
          case 'browse_server':
            expect(args['domain'], 'other.test');
            return {
              'domain': 'other.test',
              'muc_service': 'muc.other.test',
              'spaces_service': 'spaces.other.test',
              'spaces': [
                {
                  'address': {'service': 'spaces.other.test', 'node': 'music'},
                  'title': 'Music',
                  'description': 'Live sessions',
                  'rooms': [
                    {'jid': room, 'name': 'Stage', 'joinable': true},
                  ],
                },
              ],
              'loose_rooms': [],
            };
          case 'follow_space':
            expect(args['join_rooms'], isFalse);
            expect(args['space'], {
              'service': 'spaces.other.test',
              'node': 'music',
            });
            return {
              'followed': [
                {'service': 'spaces.other.test', 'node': 'music'},
              ],
              'joined': [],
              'failed': [],
              'other_server': [],
            };
          case 'followed_spaces':
            return [
              {
                'address': {'service': 'spaces.other.test', 'node': 'music'},
                'name': 'Music',
                'subscription_id': 's-1',
                'rooms': [],
                'join_new': false,
              },
            ];
          default:
            throw StateError(method);
        }
      };

      final lookup = await controller.invoke('remote.lookup', {
        'address': address,
      });
      expect(lookup['kind'], 'space');
      expect(lookup['entries'], [
        {'address': room, 'name': 'Stage', 'joinable': true},
      ]);
      final followed = await controller.invoke('remote.follow', {
        'address': address,
      });
      expect(followed['message'], contains('Following'));
      final saved = await controller.invoke('remote.saved', {}) as List;
      expect(saved.single['address'], address);
      expect(saved.single['subid'], 's-1');
      expect(ctx.calls.where((e) => e['method'] == 'add_channel'), isEmpty);
    },
  );

  test(
    'room admission uses add_channel, leave uses leave_room, and forgetRoom uses remove_channel',
    () async {
      final ctx = TestRuntimeContext();
      final controller = SurfaceRuntime(ctx);
      addTearDown(controller.dispose);
      ctx.handler = (method, args) async {
        switch (method) {
          case 'browse_server':
            return {
              'domain': 'other.test',
              'spaces': [],
              'loose_rooms': [
                {'jid': room, 'name': 'Stage', 'joinable': true},
              ],
            };
          case 'add_channel':
          case 'leave_room':
          case 'remove_channel':
            return null;
          default:
            throw StateError(method);
        }
      };

      await controller.invoke('remote.lookup', {'address': room});
      final join = await controller.invoke('remote.join', {'address': room});
      expect(join['joined'], isTrue);
      expect(ctx.calls.last['method'], 'add_channel');
      expect(ctx.calls.last['args'], {'room_jid': room, 'name': 'Stage'});

      final leave = await controller.invoke('remote.leave', {'address': room});
      expect(leave['joined'], isFalse);
      expect(ctx.calls.last['method'], 'leave_room');
      expect(ctx.calls.last['args']['room_jid'], room);

      await controller.invoke('remote.forgetRoom', {'address': room});
      expect(ctx.calls.last['method'], 'remove_channel');
      expect(ctx.calls.last['args'], {'room_jid': room});
    },
  );

  test('account change fences in-flight lookups and room admissions', () async {
    final ctx = TestRuntimeContext();
    final controller = SurfaceRuntime(ctx);
    addTearDown(controller.dispose);
    final pending = Completer<dynamic>();
    ctx.handler = (method, args) async {
      if (method == 'browse_server') return pending.future;
      throw StateError(method);
    };
    final lookup = expectLater(
      controller.invoke('remote.lookup', {'address': room}),
      throwsA(isA<AccountChanged>()),
    );
    await Future<void>.delayed(Duration.zero);
    ctx.generation++;
    controller.onAccountChanged();
    pending.complete({'domain': 'other.test', 'spaces': [], 'loose_rooms': []});
    await lookup;
    expect(ctx.calls.where((e) => e['method'] == 'add_channel'), isEmpty);
  });
}
