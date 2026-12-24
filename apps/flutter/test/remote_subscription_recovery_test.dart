import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/runtime/surfaces_runtime.dart';

import 'platform_test_context.dart';

const enabled = 'xmpp:spaces.remote.test?;node=on';
const disabled = 'xmpp:spaces.remote.test?;node=off';

Map<String, dynamic> followedSpace(String node, String subid) => {
  'address': {'service': 'spaces.remote.test', 'node': node},
  'name': node,
  'subscription_id': subid,
  'rooms': [],
  'join_new': false,
};

void main() {
  test(
    'reconnect syncs followed spaces once and invokes unfollow_space with the parsed address',
    () async {
      final ctx = TestRuntimeContext();
      final surface = SurfaceRuntime(ctx);
      addTearDown(surface.dispose);
      final spaces = [followedSpace('on', 'old-sub')];
      ctx.handler = (method, args) async {
        if (method == 'followed_spaces') return spaces;
        if (method == 'sync_space') return [];
        if (method == 'unfollow_space') return null;
        throw StateError('unexpected $method');
      };
      await Future.wait([
        surface.renewRemoteSubscriptions(),
        surface.renewRemoteSubscriptions(),
      ]);
      final syncs = ctx.calls.where((c) => c['method'] == 'sync_space');
      expect(syncs, hasLength(1));
      expect(syncs.single['args'], {
        'space': {'service': 'spaces.remote.test', 'node': 'on'},
      });

      await surface.invoke('remote.unsubscribe', {'address': enabled});
      final unfollows = ctx.calls.where((c) => c['method'] == 'unfollow_space');
      expect(unfollows, hasLength(1));
      expect(unfollows.single['args'], {
        'space': {'service': 'spaces.remote.test', 'node': 'on'},
      });
      expect(ctx.persistent['remoteSpaceUnfollows'], isEmpty);
    },
  );

  test(
    'partial unfollow survives restart and a later re-follow on another resource supersedes it',
    () async {
      final ctx = TestRuntimeContext();
      var spaces = [followedSpace('on', 'rev-1')];
      var offline = true;
      ctx.handler = (method, args) async {
        if (method == 'followed_spaces') return spaces;
        if (method == 'unfollow_space') {
          if (offline) throw StateError('host unavailable');
          return null;
        }
        if (method == 'sync_space') return [];
        throw StateError('unexpected $method');
      };
      var surface = SurfaceRuntime(ctx);
      final result = await surface.invoke('remote.unsubscribe', {
        'address': enabled,
      });
      expect(result['message'], contains('has not confirmed'));
      expect(ctx.persistent['remoteSpaceUnfollows'], contains(enabled));
      surface.dispose();

      surface = SurfaceRuntime(ctx);
      await surface.renewRemoteSubscriptions();
      expect(
        ctx.calls.where((c) => c['method'] == 'unfollow_space'),
        isNotEmpty,
      );
      expect(ctx.calls.where((c) => c['method'] == 'sync_space'), isEmpty);
      surface.dispose();

      spaces = [followedSpace('on', 'new-sub-id')];
      offline = false;
      surface = SurfaceRuntime(ctx);
      await surface.renewRemoteSubscriptions();
      expect(ctx.calls.where((c) => c['method'] == 'sync_space'), hasLength(1));
      expect(ctx.persistent['remoteSpaceUnfollows'], isEmpty);
      surface.dispose();
    },
  );

  test(
    'a previous connection cannot sync or write after account replacement',
    () async {
      final ctx = TestRuntimeContext();
      final read = Completer<dynamic>();
      final first = Completer<void>();
      ctx.handler = (method, args) async {
        if (method == 'followed_spaces') {
          first.complete();
          return read.future;
        }
        throw StateError('unexpected $method');
      };
      final surface = SurfaceRuntime(ctx);
      addTearDown(surface.dispose);
      final renewal = surface.renewRemoteSubscriptions();
      await first.future;
      ctx.generation++;
      ctx.jid = 'bob@home.test';
      ctx.persistent = {};
      surface.onAccountChanged();
      read.complete([followedSpace('on', 'a')]);
      await expectLater(renewal, completes);
      expect(ctx.calls.map((c) => c['method']), ['followed_spaces']);
      expect(ctx.persistent, isEmpty);
    },
  );
}
