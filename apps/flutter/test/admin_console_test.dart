// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/app.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/surfaces.dart';
import 'package:waddle_flutter/runtime/surfaces_runtime.dart';

import 'platform_test_context.dart';

void main() {
  const space = {'space_jid': 'spaces.example', 'space_node': 's1'};
  const room = {'channel_jid': 'lobby@rooms.example'};
  const lobby = {
    ...room,
    'name': 'Lobby',
    'members_only': true,
    'channel_type': 'text',
    'is_public': false,
    'occupant_count': 1,
    'member_count': 2,
  };
  const account = 'alice@example';
  Map<String, dynamic> page(List<Map<String, dynamic>> rows, [String? next]) =>
      {'entries': rows, 'nextCursor': next};

  Future<WaddleBridge> open(
    WidgetTester tester,
    CommandInvoker command, {
    bool owner = true,
  }) async {
    final bridge = WaddleBridge(
      commandInvoker: command,
      events: const Stream.empty(),
    );
    addTearDown(bridge.dispose);
    bridge.acceptEvent({
      'topic': 'home',
      'generation': 1,
      'data': {'isCommunityOwner': owner},
    });
    bridge.acceptEvent({
      'topic': 'connection',
      'generation': 1,
      'data': {'state': 'ready'},
    });
    await tester.pumpWidget(
      MaterialApp(home: CommunityAdminScreen(bridge: bridge)),
    );
    await tester.pumpAndSettle();
    return bridge;
  }

  Future<void> tap(WidgetTester tester, String label) async {
    await tester.tap(find.text(label).last);
    await tester.pumpAndSettle();
  }

  test(
    'binds list records, compound space IDs and room moderation to the native schema',
    () async {
      final context = TestRuntimeContext()
        ..handler = (method, args) async => {
          'entries': [],
          'next_cursor': null,
        };
      final runtime = SurfaceRuntime(context);
      addTearDown(runtime.dispose);
      await runtime.invoke('admin.rooms', {
        ...space,
        'prefix': 'dev',
        'afterCursor': 'c',
      });
      expect(context.calls.last, {
        'method': 'admin_channels_list',
        'args': {
          'args': {
            ...space,
            'prefix': 'dev',
            'page_size': 50,
            'after_cursor': 'c',
          },
        },
      });
      await runtime.invoke('admin.setRole', {
        ...space,
        'member_jid': account,
        'role': 'admin',
      });
      expect(context.calls.last, {
        'method': 'admin_spaces_set_role',
        'args': {...space, 'member_jid': account, 'role': 'admin'},
      });
      await runtime.invoke('admin.kick', {
        ...room,
        'occupant_jid': account,
        'reason': ' Stop ',
      });
      expect(context.calls.last, {
        'method': 'admin_channels_kick',
        'args': {...room, 'occupant_jid': account, 'reason': 'Stop'},
      });
      await expectLater(
        runtime.invoke('admin.deleteSpace', {'space_jid': space['space_jid']}),
        throwsArgumentError,
      );
    },
  );

  testWidgets('admin route requires the active account to be an owner', (
    tester,
  ) async {
    var requests = 0;
    final bridge = await open(tester, (method, args) async {
      requests++;
      return page([]);
    }, owner: false);
    expect(requests, 0);
    expect(find.text('Community owner access is required.'), findsOneWidget);
    bridge.acceptEvent({
      'topic': 'home',
      'generation': 1,
      'data': {'isCommunityOwner': true},
    });
    await tester.pumpAndSettle();
    expect(requests, 1);
    bridge.acceptEvent({
      'topic': 'session',
      'generation': 2,
      'data': {'state': 'ready'},
    });
    await tester.pumpAndSettle();
    expect(find.text('Spaces'), findsNothing);
    expect(requests, 1);
  });

  testWidgets(
    'space pages retain nodes on a shared service and confirm cascade deletion',
    (tester) async {
      final deleted = <Map<String, dynamic>>[];
      Map<String, dynamic> entry(String node, String name) => {
        ...space,
        'space_node': node,
        'name': name,
        'channel_count': 2,
        'member_count': 3,
      };
      await open(tester, (method, args) async {
        if (method == 'admin.spaces') {
          if (args['afterCursor'] == 'next') {
            return page([entry('s1', 'Oak'), entry('s2', 'Elm')], 'next');
          }
          return page([entry('s1', 'Oak')], 'next');
        }
        if (method == 'admin.deleteSpace') deleted.add(args);
        return page([]);
      });
      await tap(tester, 'Spaces');
      await tap(tester, 'Load more');
      expect(find.text('Oak'), findsOneWidget);
      expect(find.text('Elm'), findsOneWidget);
      expect(find.text('Load more'), findsNothing);
      await tap(tester, 'Elm');
      await tester.tap(find.byType(PopupMenuButton<String>));
      await tester.pumpAndSettle();
      await tap(tester, 'Delete space');
      expect(find.textContaining('and its rooms'), findsOneWidget);
      await tap(tester, 'Cancel');
      expect(deleted, isEmpty);
      await tester.tap(find.byType(PopupMenuButton<String>));
      await tester.pumpAndSettle();
      await tap(tester, 'Delete space');
      await tap(tester, 'Confirm');
      expect(deleted, [
        {...space, 'space_node': 's2'},
      ]);
    },
  );

  testWidgets(
    'occupant removal names membership consequences and sends the bare account plus reason',
    (tester) async {
      final kicked = <Map<String, dynamic>>[];
      await open(tester, (method, args) async {
        if (method == 'admin.rooms') return page([lobby]);
        if (method == 'admin.occupants') {
          return page([
            {
              'real_jid': '$account/phone',
              'nick': 'Alice',
              'role': 'participant',
              'affiliation': 'member',
            },
          ]);
        }
        if (method == 'admin.kick') kicked.add(args);
        return page([]);
      });
      await tap(tester, 'Rooms');
      await tap(tester, 'Lobby');
      await tap(tester, 'Alice');
      await tap(tester, 'Remove from room');
      expect(find.textContaining('end their membership'), findsOneWidget);
      expect(kicked, isEmpty);
      await tester.enterText(find.byType(TextField), 'Moderation');
      await tap(tester, 'Confirm');
      expect(kicked, [
        {...room, 'occupant_jid': account, 'reason': 'Moderation'},
      ]);
    },
  );
  test(
    'forwards tenant_domain inside args for record RPCs and top-level otherwise',
    () async {
      final context = TestRuntimeContext()
        ..handler = (method, args) async => {
          'entries': [],
          'next_cursor': null,
        };
      final runtime = SurfaceRuntime(context);
      addTearDown(runtime.dispose);

      await runtime.invoke('admin.users', {'tenantDomain': 'tenant.example'});
      expect(context.calls.last, {
        'method': 'admin_users_list',
        'args': {
          'prefix': null,
          'page_size': 50,
          'after_cursor': null,
          'tenant_domain': 'tenant.example',
        },
      });

      await runtime.invoke('admin.spaces', {'tenantDomain': 'tenant.example'});
      expect(context.calls.last, {
        'method': 'admin_spaces_list',
        'args': {
          'args': {
            'prefix': null,
            'page_size': 50,
            'after_cursor': null,
            'tenant_domain': 'tenant.example',
          },
        },
      });

      await runtime.invoke('admin.rooms', {
        ...space,
        'tenantDomain': 'tenant.example',
      });
      expect(context.calls.last, {
        'method': 'admin_channels_list',
        'args': {
          'args': {
            ...space,
            'prefix': null,
            'page_size': 50,
            'after_cursor': null,
            'tenant_domain': 'tenant.example',
          },
        },
      });

      await runtime.invoke('admin.setRole', {
        ...space,
        'member_jid': account,
        'role': 'admin',
        'tenantDomain': 'tenant.example',
      });
      expect(context.calls.last, {
        'method': 'admin_spaces_set_role',
        'args': {
          ...space,
          'member_jid': account,
          'role': 'admin',
          'tenant_domain': 'tenant.example',
        },
      });

      await runtime.invoke('admin.kick', {
        ...room,
        'occupant_jid': account,
        'tenantDomain': 'tenant.example',
      });
      expect(context.calls.last, {
        'method': 'admin_channels_kick',
        'args': {
          ...room,
          'occupant_jid': account,
          'reason': null,
          'tenant_domain': 'tenant.example',
        },
      });
    },
  );
  testWidgets(
    'delegated tenant admin enters admin console defaulting to administered tenant',
    (tester) async {
      final recorded = <Map<String, dynamic>>[];
      final bridge = WaddleBridge(
        commandInvoker: (method, args) async {
          recorded.add({'method': method, 'args': args});
          return page([]);
        },
        events: const Stream.empty(),
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'generation': 1,
        'data': {'jid': account},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'generation': 1,
        'data': {
          'isCommunityOwner': false,
          'homeDomain': 'home.example',
          'administeredTenants': ['tenant.example'],
        },
      });
      bridge.acceptEvent({
        'topic': 'connection',
        'generation': 1,
        'data': {'state': 'ready'},
      });
      await tester.pumpWidget(
        MaterialApp(home: CommunityAdminScreen(bridge: bridge)),
      );
      await tester.pumpAndSettle();

      expect(find.text('Community owner access is required.'), findsNothing);
      expect(find.text('Tenant domain'), findsNothing);
      expect(recorded.last['method'], 'admin.users');
      expect(recorded.last['args']['tenantDomain'], 'tenant.example');
    },
  );
  testWidgets(
    'multi-tenant owner switches tenant domain and propagates it to admin RPCs',
    (tester) async {
      final recorded = <Map<String, dynamic>>[];
      final bridge = WaddleBridge(
        commandInvoker: (method, args) async {
          recorded.add({'method': method, 'args': args});
          if (method == 'admin.users') {
            final tenant = args['tenantDomain'];
            return page([
              {
                'jid': tenant == 'tenant.example'
                    ? 'bob@tenant.example'
                    : account,
              },
            ]);
          }
          return page([]);
        },
        events: const Stream.empty(),
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'generation': 1,
        'data': {'jid': account},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'generation': 1,
        'data': {
          'isCommunityOwner': true,
          'homeDomain': 'home.example',
          'administeredTenants': ['tenant.example'],
        },
      });
      bridge.acceptEvent({
        'topic': 'connection',
        'generation': 1,
        'data': {'state': 'ready'},
      });
      await tester.pumpWidget(
        MaterialApp(home: CommunityAdminScreen(bridge: bridge)),
      );
      await tester.pumpAndSettle();

      expect(find.text('Tenant domain'), findsOneWidget);
      expect(find.text(account), findsOneWidget);
      expect(recorded.last['args']['tenantDomain'], 'home.example');

      await tester.tap(find.byType(DropdownButtonFormField<String>));
      await tester.pumpAndSettle();
      await tester.tap(find.text('tenant.example').last);
      await tester.pumpAndSettle();

      expect(find.text('bob@tenant.example'), findsOneWidget);
      expect(recorded.last['method'], 'admin.users');
      expect(recorded.last['args']['tenantDomain'], 'tenant.example');
    },
  );
  testWidgets(
    'SettingsScreen shows Community users tile for delegated tenant admins',
    (tester) async {
      final bridge = WaddleBridge(
        commandInvoker: (_, _) async => null,
        events: const Stream.empty(),
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'generation': 1,
        'data': {'jid': account},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'generation': 1,
        'data': {
          'isCommunityOwner': false,
          'administeredTenants': ['tenant.example'],
        },
      });
      await tester.pumpWidget(
        MaterialApp(home: SettingsScreen(bridge: bridge)),
      );
      await tester.scrollUntilVisible(find.text('Community users'), 250);
      await tester.pumpAndSettle();

      expect(find.text('Community users'), findsOneWidget);
    },
  );
  testWidgets(
    'WaddleShell sidebar shows Community administration button for delegated tenant admins',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(1440, 900);
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final bridge = WaddleBridge(
        commandInvoker: (_, _) async => <dynamic>[],
        events: const Stream.empty(),
      );
      addTearDown(bridge.dispose);
      bridge.acceptEvent({
        'topic': 'session',
        'generation': 1,
        'data': {'state': 'ready', 'jid': account},
      });
      bridge.acceptEvent({
        'topic': 'home',
        'generation': 1,
        'data': {
          'settled': true,
          'isCommunityOwner': false,
          'administeredTenants': ['tenant.example'],
        },
      });
      await tester.pumpWidget(MaterialApp(home: WaddleShell(bridge: bridge)));
      await tester.pumpAndSettle();

      expect(find.byTooltip('Community administration'), findsOneWidget);
    },
  );
}
