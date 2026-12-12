import 'dart:async';

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/app.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/conversation.dart';
import 'package:waddle_flutter/features/surfaces.dart';
import 'package:waddle_flutter/main.dart';

void main() {
  testWidgets('incoming calls appear over settings and present once per call', (
    tester,
  ) async {
    final bridge = WaddleBridge(
      events: const Stream<dynamic>.empty(),
      commandInvoker: (method, args) async => null,
    );
    addTearDown(bridge.dispose);
    bridge.acceptEvent({
      'topic': 'session',
      'data': {'state': 'ready', 'jid': 'me@example.org'},
    });
    bridge.acceptEvent({
      'topic': 'home',
      'data': {'settled': true},
    });
    await tester.pumpWidget(
      MaterialApp(
        restorationScopeId: 'test',
        home: WaddleShell(bridge: bridge),
      ),
    );
    await tester.tap(find.byTooltip('Settings'));
    await tester.pumpAndSettle();
    expect(find.byType(SettingsScreen), findsOneWidget);
    bridge.acceptEvent({
      'topic': 'call',
      'data': {
        'state': 'incoming',
        'sid': 'first',
        'peerJid': 'alex@example.org',
        'video': false,
      },
    });
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.byType(ActiveCallScreen), findsOneWidget);
    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    bridge.acceptEvent({
      'topic': 'call',
      'data': {
        'state': 'incoming',
        'sid': 'first',
        'peerJid': 'alex@example.org',
        'video': false,
      },
    });
    await tester.pump();
    expect(find.byType(ActiveCallScreen), findsNothing);
    bridge.acceptEvent({
      'topic': 'call',
      'data': {
        'state': 'incoming',
        'sid': 'successor',
        'peerJid': 'blair@example.org',
        'video': false,
      },
    });
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.byType(ActiveCallScreen), findsOneWidget);
    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets(
    'active conversation restores after Android process restoration',
    (tester) async {
      final bridge = WaddleBridge(
        events: const Stream<dynamic>.empty(),
        commandInvoker: (method, args) async => null,
      );
      addTearDown(bridge.dispose);
      tester.view.physicalSize = const Size(400, 900);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'me@example.org'},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'data': {
          'settled': true,
          'rooms': [
            {'jid': 'general@example.org', 'name': 'General'},
          ],
        },
      });
      await tester.pumpWidget(
        MaterialApp(
          restorationScopeId: 'test',
          home: WaddleShell(bridge: bridge),
        ),
      );
      await tester.tap(find.text('General'));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 400));
      expect(find.byType(ConversationScreen), findsOneWidget);
      final conversationState = tester.state(find.byType(ConversationScreen));
      await tester.enterText(
        find.descendant(
          of: find.byType(ConversationScreen),
          matching: find.byType(TextField),
        ),
        'Draft before folding',
      );
      tester.view.physicalSize = const Size(1200, 900);
      await tester.pump();
      expect(
        tester.state(find.byType(ConversationScreen)),
        same(conversationState),
      );
      expect(find.text('Draft before folding'), findsOneWidget);
      tester.view.physicalSize = const Size(400, 900);
      await tester.pump();
      expect(
        tester.state(find.byType(ConversationScreen)),
        same(conversationState),
      );
      bridge.acceptEvent({
        'topic': 'navigate',
        'data': {
          'jid': 'general@example.org',
          'title': 'General',
          'group': true,
        },
      });
      await tester.pump();
      expect(
        find.byType(ConversationScreen, skipOffstage: false),
        findsOneWidget,
      );
      expect(
        tester.state(find.byType(ConversationScreen)),
        same(conversationState),
      );
      await tester.restartAndRestore();
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 400));
      final restored = tester.widget<ConversationScreen>(
        find.byType(ConversationScreen),
      );
      expect(restored.jid, 'general@example.org');
      expect(restored.group, isTrue);
      expect(find.text('Draft before folding'), findsOneWidget);
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );

  testWidgets(
    'device authorization passes the chosen provider ID to the app runtime',
    (tester) async {
      final commands = <(String, Map<String, dynamic>)>[];
      final bridge = WaddleBridge(
        events: const Stream<dynamic>.empty(),
        commandInvoker: (method, args) async {
          commands.add((method, args));
          return null;
        },
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'signedOut'},
      });
      bridge.acceptEvent({
        'topic': 'login',
        'data': {
          'state': 'providers',
          'providers': [
            {'id': 'community', 'name': 'Community'},
          ],
        },
      });
      await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
      await tester.ensureVisible(find.text('Sign in with Community'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Sign in with Community'));
      await tester.pump();
      expect(
        commands.where((command) => command.$1 == 'login.select').single.$2,
        {'id': 'community'},
      );
    },
  );

  testWidgets(
    'phone home becomes a persistent room sidebar beside the desktop dashboard',
    (tester) async {
      final bridge = WaddleBridge(
        events: const Stream<dynamic>.empty(),
        commandInvoker: (method, args) async => null,
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'me@example.org'},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'data': {
          'rooms': [
            {'jid': 'room@example.org', 'name': 'General', 'unread': 2},
          ],
          'dmPeers': [],
          'people': [],
          'settled': true,
        },
      });
      tester.view.physicalSize = const Size(400, 900);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      await tester.pumpWidget(
        MaterialApp(
          theme: ThemeData(useMaterial3: true),
          home: WaddleShell(bridge: bridge),
        ),
      );
      expect(find.byTooltip('Browse all rooms'), findsOneWidget);
      expect(find.text('Jump into General'), findsNothing);
      expect(find.text('General'), findsOneWidget);
      tester.view.physicalSize = const Size(1200, 900);
      await tester.pumpAndSettle();
      expect(find.text('Jump into General'), findsOneWidget);
      await tester.tap(find.text('General').first);
      await tester.pumpAndSettle();
      expect(find.byType(ConversationScreen), findsOneWidget);
      expect(find.byTooltip('Browse all rooms'), findsOneWidget);
      await tester.tap(find.text('Home'));
      await tester.pumpAndSettle();
      expect(find.text('Jump into General'), findsOneWidget);
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );

  testWidgets('appearance and privacy controls write application preferences', (
    tester,
  ) async {
    final commands = <(String, Map<String, dynamic>)>[];
    final bridge = WaddleBridge(
      events: const Stream<dynamic>.empty(),
      commandInvoker: (method, args) async {
        commands.add((method, args));
        return null;
      },
    );
    addTearDown(bridge.dispose);
    bridge.acceptEvent({
      'topic': 'preferences',
      'data': {'wallpaperColors': false},
    });
    await tester.pumpWidget(MaterialApp(home: SettingsScreen(bridge: bridge)));
    await tester.tap(find.widgetWithText(SwitchListTile, 'Wallpaper colors'));
    await tester.pump();
    expect(
      commands.where((command) => command.$1 == 'preferences.set').single.$2,
      {'key': 'wallpaperColors', 'value': true},
    );
    await tester.tap(find.text('Newest first'));
    await tester.pumpAndSettle();
    expect(commands.last.$2, {'key': 'timeline', 'value': 'social'});

    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(320, 740);
    addTearDown(tester.view.resetDevicePixelRatio);
    addTearDown(tester.view.resetPhysicalSize);
    await tester.pumpAndSettle();
    final oneServer = find.widgetWithText(
      RadioListTile<String>,
      'One at a time',
    );
    await tester.ensureVisible(oneServer);
    await tester.pumpAndSettle();
    await tester.tap(oneServer);
    await tester.pumpAndSettle();
    expect(commands.last.$2, {'key': 'serversView', 'value': 'one'});
  });
  testWidgets('Activity opens the selected unread thread', (tester) async {
    final bridge = WaddleBridge(
      events: const Stream<dynamic>.empty(),
      commandInvoker: (method, args) async => null,
    );
    addTearDown(bridge.dispose);
    bridge.acceptEvent({
      'topic': 'session',
      'data': {'state': 'ready', 'jid': 'me@example.org'},
    });
    bridge.acceptEvent({
      'topic': 'home',
      'data': {'settled': true},
    });
    bridge.acceptEvent({
      'topic': 'activity',
      'data': {
        'entries': [
          {
            'jid': 'alex@example.org',
            'name': 'Alex',
            'group': false,
            'threadId': 'archive-42',
            'unread': 2,
          },
        ],
      },
    });
    await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
    await tester.tap(find.text('Inbox').last);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Thread in Alex'));
    await tester.pumpAndSettle();
    final page = tester.widget<ConversationScreen>(
      find.byType(ConversationScreen),
    );
    expect(page.jid, 'alex@example.org');
    expect(page.threadId, 'archive-42');
    expect(page.group, isFalse);
    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets(
    'global Threads filters on the server, pages without duplicate rows and opens the room thread',
    (tester) async {
      final calls = <(String, Map<String, dynamic>)>[];
      final bridge = WaddleBridge(
        events: const Stream<dynamic>.empty(),
        commandInvoker: (method, args) async {
          calls.add((method, Map.of(args)));
          if (method != 'threads.list') return null;
          final extra = args['after_cursor'] == 'cursor';
          return {
            'entries': [
              {
                'channel': 'general@rooms.example.org',
                'thread_id': 'root',
                'preview': 'Root thread',
                'unread': 1,
                'reply_count': 5,
              },
              if (extra)
                {
                  'channel': 'alex@example.org',
                  'thread_id': 'dm-thread',
                  'preview': 'DM thread',
                  'reply_count': 1,
                },
            ],
            'next_cursor': extra ? null : 'cursor',
          };
        },
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'me@example.org'},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'data': {
          'settled': true,
          'rooms': [
            {'jid': 'general@rooms.example.org', 'name': 'General'},
          ],
        },
      });
      await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
      await tester.tap(find.text('Inbox').last);
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Threads'));
      await tester.pumpAndSettle();
      expect(find.text('Root thread'), findsOneWidget);
      await tester.tap(find.byTooltip('Thread status'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Following').last);
      await tester.pumpAndSettle();
      expect(calls.last.$2['status'], 'following');
      await tester.tap(find.text('Load more threads'));
      await tester.pumpAndSettle();
      expect(calls.last.$2['after_cursor'], 'cursor');
      expect(find.text('DM thread'), findsOneWidget);
      expect(find.text('Root thread'), findsOneWidget);
      await tester.tap(find.text('Root thread'));
      await tester.pumpAndSettle();
      final page = tester.widget<ConversationScreen>(
        find.byType(ConversationScreen),
      );
      expect(page.jid, 'general@rooms.example.org');
      expect(page.group, isTrue);
      expect(page.threadId, 'root');
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );

  testWidgets(
    'thread notification opens and deduplicates its restored thread route',
    (tester) async {
      final commands = <(String, Map<String, dynamic>)>[];
      final bridge = WaddleBridge(
        events: const Stream<dynamic>.empty(),
        commandInvoker: (method, args) async {
          commands.add((method, args));
          return null;
        },
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'generation': 1,
        'topic': 'session',
        'data': {'state': 'ready', 'jid': 'me@example.org'},
      });
      bridge.acceptEvent({
        'generation': 1,
        'topic': 'home',
        'data': {'settled': true, 'rooms': [], 'dmPeers': [], 'people': []},
      });
      await tester.pumpWidget(
        MaterialApp(
          restorationScopeId: 'thread-notification',
          home: WaddleShell(bridge: bridge),
        ),
      );
      const target = {
        'jid': 'general@example.org',
        'title': 'General',
        'group': true,
        'threadId': 'root-message',
      };
      bridge.acceptEvent({
        'generation': 1,
        'topic': 'navigate',
        'data': target,
      });
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<ConversationScreen>(find.byType(ConversationScreen))
            .threadId,
        'root-message',
      );
      expect(
        commands
            .where((item) => item.$1 == 'conversation.open')
            .single
            .$2['threadId'],
        'root-message',
      );
      bridge.acceptEvent({
        'generation': 1,
        'topic': 'navigate',
        'data': target,
      });
      await tester.pumpAndSettle();
      expect(
        find.byType(ConversationScreen, skipOffstage: false),
        findsOneWidget,
      );
      await tester.restartAndRestore();
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<ConversationScreen>(find.byType(ConversationScreen))
            .threadId,
        'root-message',
      );
      bridge.acceptEvent({
        'generation': 1,
        'topic': 'navigate',
        'data': {
          'jid': 'general@example.org',
          'title': 'General',
          'group': true,
        },
      });
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<ConversationScreen>(find.byType(ConversationScreen))
            .threadId,
        isNull,
      );
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );

  testWidgets('the app error banner renders above routes and dismisses', (
    tester,
  ) async {
    final bridge = WaddleBridge(
      events: const Stream<dynamic>.empty(),
      commandInvoker: (method, args) async => null,
    );
    bridge.acceptEvent({
      'topic': 'session',
      'data': {'state': 'signedOut'},
    });
    // The signed-out screen animates indefinitely, so pump fixed frames.
    await tester.pumpWidget(WaddleApp(bridge: bridge));
    await tester.pump(const Duration(seconds: 1));
    bridge.acceptEvent({
      'topic': 'error',
      'data': {'message': 'Reconnecting failed'},
    });
    await tester.pump(const Duration(seconds: 1));
    // The banner sits in MaterialApp.builder, above the Navigator's Overlay;
    // its dismiss tooltip must still find one.
    expect(tester.takeException(), isNull);
    expect(find.text('Reconnecting failed'), findsOneWidget);
    await tester.longPress(find.byTooltip('Dismiss error'));
    await tester.pump(const Duration(seconds: 1));
    expect(tester.takeException(), isNull);
    await tester.tap(find.byTooltip('Dismiss error'));
    await tester.pump(const Duration(seconds: 1));
    expect(bridge.error, isNull);
    expect(find.text('Reconnecting failed'), findsNothing);
    // WaddleApp owns and disposes the bridge.
    await tester.pumpWidget(const SizedBox.shrink());
  });
}
