part of 'surfaces_runtime.dart';

Map<String, String>? parseSpaceAddress(String raw) {
  final trimmed = raw.trim();
  if (trimmed.isEmpty) return null;
  if (trimmed.startsWith('xmpp:')) {
    final rest = trimmed.substring(5);
    final semi = rest.indexOf('?;node=');
    if (semi > 0) {
      final service = rest.substring(0, semi).trim();
      final node = Uri.decodeComponent(rest.substring(semi + 7).trim());
      if (service.isNotEmpty && node.isNotEmpty) {
        return {'service': service, 'node': node};
      }
    }
    final uri = Uri.tryParse(trimmed);
    final service = uri?.path.trim() ?? '';
    final node = uri?.queryParameters['node']?.trim() ?? '';
    if (service.isNotEmpty && node.isNotEmpty) {
      return {'service': service, 'node': node};
    }
  }
  return null;
}

String formatSpaceAddress(Map<String, dynamic> address) {
  final service = '${address['service'] ?? ''}'.trim();
  final node = '${address['node'] ?? ''}'.trim();
  return 'xmpp:$service?;node=${Uri.encodeQueryComponent(node)}';
}

String serverDomainFromHost(String host) {
  final lower = host.trim().toLowerCase();
  for (final prefix in const ['spaces.', 'muc.', 'conference.', 'rooms.']) {
    if (lower.startsWith(prefix)) {
      final rest = lower.substring(prefix.length);
      if (rest.contains('.')) return rest;
    }
  }
  return lower;
}

extension RemoteSubscriptions on SurfaceRuntime {
  Map<String, dynamic> get _unfollowIntents =>
      runtimeMap(context.persistent['remoteSpaceUnfollows']);

  Future<void> _setUnfollowIntent(
    String address,
    Map<String, dynamic>? intent,
  ) async {
    final owner = _owner;
    requireGeneration(context, owner);
    final intents = _unfollowIntents;
    if (intent == null) {
      intents.remove(address);
    } else {
      intents[address] = intent;
    }
    context.persistent['remoteSpaceUnfollows'] = intents;
    await context.persist();
    requireGeneration(context, owner);
  }

  void _requireRemoteSession(int epoch) {
    requireGeneration(context, _owner);
    if (_disposed || epoch != _remoteEpoch) throw const AccountChanged();
  }

  Future<List<Map<String, dynamic>>> _readFollowedSpaces() {
    final current = _remoteRead;
    if (current != null) return current;
    final epoch = _remoteEpoch;
    late final Future<List<Map<String, dynamic>>> load;
    load = _rpc('followed_spaces')
        .then((value) {
          _requireRemoteSession(epoch);
          return [
            for (final raw in runtimeRows(value))
              if (raw['address'] is Map)
                {
                  ...raw,
                  'address': formatSpaceAddress(runtimeMap(raw['address'])),
                  'space': runtimeMap(raw['address']),
                  'subid': raw['subscription_id'],
                  'follow': true,
                },
          ];
        })
        .whenComplete(() {
          if (identical(load, _remoteRead)) _remoteRead = null;
        });
    _remoteRead = load;
    return load;
  }

  Future<void> renewRemoteSubscriptions() => runZoned(() async {
    if (_remoteRenewed || _disposed) return;
    _remoteRenewed = true;
    final epoch = _remoteEpoch;
    try {
      final entries = await _readFollowedSpaces();
      _requireRemoteSession(epoch);
      final byAddress = {
        for (final row in entries) row['address'] as String: row,
      };
      final addresses = {...byAddress.keys, ..._unfollowIntents.keys}.toList();
      // Stagger federated requests to avoid flooding the home server on login.
      for (var start = 0; start < addresses.length; start += 4) {
        _requireRemoteSession(epoch);
        await Future.wait(
          addresses.skip(start).take(4).map((address) async {
            if (_remoteBusy.containsKey(address)) return;
            late final Future<void> job;
            job = _renewRemoteSpace(address, byAddress[address], epoch)
                .whenComplete(() {
                  if (identical(_remoteRenewals[address], job)) {
                    _remoteRenewals.remove(address);
                  }
                });
            _remoteRenewals[address] = job;
            await job;
          }),
        );
      }
    } catch (_) {
      if (epoch == _remoteEpoch) _remoteRenewed = false;
    }
  }, zoneValues: {SurfaceRuntime._commandOwner: context.generation});

  Future<void> _renewRemoteSpace(
    String address,
    Map<String, dynamic>? entry,
    int epoch,
  ) async {
    try {
      final intent = runtimeMap(_unfollowIntents[address]);
      if (intent.isNotEmpty) {
        final subid = entry?['subid'] ?? entry?['subscription_id'];
        final followedAgain =
            entry?['follow'] == true &&
            intent['subid'] is String &&
            subid is String &&
            subid != intent['subid'];
        if (!followedAgain) {
          await _finishUnfollow(address, intent, epoch);
          return;
        }
        await _setUnfollowIntent(address, null);
      }
      _requireRemoteSession(epoch);
      if (entry == null || _remoteBusy.containsKey(address)) return;
      final space = runtimeMap(entry['space']).isNotEmpty
          ? runtimeMap(entry['space'])
          : parseSpaceAddress(address);
      if (space == null || space.isEmpty) return;
      await _rpc('sync_space', {'space': space});
      _requireRemoteSession(epoch);
      _remoteRenewalStatus[address] = 'Following';
    } on AccountChanged {
      rethrow;
    } catch (error) {
      _requireRemoteSession(epoch);
      _remoteRenewalStatus[address] = 'Updates unavailable: $error';
    }
  }

  /// Complete pending explicit unfollow on reconnect when a prior unsubscribe
  /// failed against an unreachable remote host.
  Future<String> _finishUnfollow(
    String address,
    Map<String, dynamic> intent,
    int epoch,
  ) async {
    final space =
        (intent['space'] is Map
            ? runtimeMap(intent['space'])
            : parseSpaceAddress(address)) ??
        <String, dynamic>{};
    var unfollowed = intent['hostDone'] == true;
    if (!unfollowed && space['service'] != null && space['node'] != null) {
      try {
        await _rpc('unfollow_space', {
          'space': {
            'service': '${space['service']}',
            'node': '${space['node']}',
          },
        });
        _requireRemoteSession(epoch);
        unfollowed = true;
      } on AccountChanged {
        rethrow;
      } catch (_) {
        _requireRemoteSession(epoch);
      }
    }
    _requireRemoteSession(epoch);
    await _setUnfollowIntent(
      address,
      unfollowed ? null : {...intent, 'hostDone': false},
    );
    _remoteUnsaved.remove(address);
    final status = unfollowed
        ? 'Unsubscribed from Space updates.'
        : 'Updates are turned off on this device. The host has not confirmed the unsubscribe.';
    _remoteRenewalStatus[address] = status;
    return status;
  }
}
