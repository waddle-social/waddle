part of 'surfaces_runtime.dart';

extension RemoteCommunitiesRuntime on SurfaceRuntime {
  void remoteDisconnected() {
    _remoteEpoch++;
    _remoteRenewed = false;
    _remoteRead = null;
    _remoteRenewalStatus.clear();
    _remoteRenewals.clear();
    _remoteNicks.clear();
    _remoteOffers.clear();
  }

  void _remotePresenceEvent(Map<String, dynamic> data) {
    final from = data['from'];
    if (from is! String) return;
    final room = bareJid(from);
    final nick = from.contains('/')
        ? from.substring(from.indexOf('/') + 1)
        : '';
    if (nick.isEmpty ||
        !(data['muc_status_codes'] as List? ?? []).contains(110)) {
      return;
    }
    if (data['presence_type'] != 'unavailable') {
      _remoteNicks[room] = nick;
    } else {
      _remoteNicks.remove(room);
    }
  }

  Future<List<Map<String, dynamic>>> _savedSpaces() async {
    final rows = await _readFollowedSpaces();
    return [
      for (final row in rows)
        {
          ...row,
          if (_remoteRenewalStatus[row['address']] != null)
            'status': _remoteRenewalStatus[row['address']],
          if (_unfollowIntents.containsKey(row['address'])) 'stopping': true,
        },
    ];
  }

  void _rememberOffer(String key, Map<String, dynamic> row) {
    if (_remoteOffers.length >= 256) {
      _remoteOffers.remove(_remoteOffers.keys.first);
    }
    _remoteOffers[key] = row;
  }

  Map<String, dynamic> _spaceOfferFromListing(
    Map<String, dynamic> space,
    String canonicalAddress,
  ) {
    final addr = runtimeMap(space['address']);
    final rooms = runtimeRows(space['rooms']);
    return {
      'kind': 'space',
      'address': canonicalAddress,
      'space': addr,
      'name': space['title'] ?? addr['node'] ?? canonicalAddress,
      if (space['description'] != null) 'description': space['description'],
      'entries': [
        for (final room in rooms)
          {
            'address': room['jid'],
            'name': room['name'] ?? room['jid'],
            'joinable': room['joinable'] != false,
          },
      ],
    };
  }

  Future<dynamic> _browseServerRpc(String domain) async {
    try {
      final result = await _rpc('browse_server', {'domain': domain});
      if (context case final SessionRuntime session) {
        session.setServerUnreachable(domain, false);
      }
      return result;
    } on AccountChanged {
      rethrow;
    } catch (_) {
      if (context case final SessionRuntime session) {
        session.setServerUnreachable(domain, true);
      }
      rethrow;
    }
  }

  Future<Map<String, dynamic>> _lookupAddress(String rawAddress) async {
    final address = rawAddress.trim();
    final spaceAddr = parseSpaceAddress(address);
    if (spaceAddr != null) {
      final canonical = formatSpaceAddress(spaceAddr);
      final domain = serverDomainFromHost(spaceAddr['service']!);
      final listing = runtimeMap(await _browseServerRpc(domain));
      final matched = runtimeRows(listing['spaces']).where((space) {
        final addr = runtimeMap(space['address']);
        return addr['service'] == spaceAddr['service'] &&
            addr['node'] == spaceAddr['node'];
      }).firstOrNull;
      final row = matched != null
          ? _spaceOfferFromListing(matched, canonical)
          : <String, dynamic>{
              'kind': 'other',
              'address': canonical,
              'space': spaceAddr,
              'name': canonical,
              'entries': const <Map<String, dynamic>>[],
            };
      _rememberOffer(canonical, row);
      return row;
    }

    if (address.contains('@')) {
      final roomJid = bareJid(address);
      final host = roomJid.split('@').last;
      final domain = serverDomainFromHost(host);
      final listing = runtimeMap(await _browseServerRpc(domain));
      Map<String, dynamic>? found;
      for (final room in runtimeRows(listing['loose_rooms'])) {
        if (bareJid('${room['jid'] ?? ''}') == roomJid) {
          found = room;
          break;
        }
      }
      found ??= runtimeRows(listing['spaces'])
          .expand((space) => runtimeRows(space['rooms']))
          .where((room) => bareJid('${room['jid'] ?? ''}') == roomJid)
          .firstOrNull;
      final row = <String, dynamic>{
        'kind': 'room',
        'address': roomJid,
        'name': found?['name'] ?? roomJid,
        'joinable': found?['joinable'] != false,
        'entries': const <Map<String, dynamic>>[],
      };
      _rememberOffer(roomJid, row);
      return {...row, 'joined': _remoteNicks.containsKey(roomJid)};
    }

    final domain = serverDomainFromHost(address);
    final listing = runtimeMap(await _browseServerRpc(domain));
    final serverDomain = '${listing['domain'] ?? domain}';
    final displayName = await _rpc('server_display_name', {
      'domain': serverDomain,
    });
    final spaces = runtimeRows(listing['spaces']);
    final looseRooms = runtimeRows(listing['loose_rooms']);
    final row = <String, dynamic>{
      'kind': 'server',
      'address': serverDomain,
      'domain': serverDomain,
      'name': displayName is String && displayName.isNotEmpty
          ? displayName
          : serverDomain,
      'spaces': [
        for (final space in spaces)
          if (space['address'] is Map)
            _spaceOfferFromListing(
              space,
              formatSpaceAddress(runtimeMap(space['address'])),
            ),
      ],
      'loose_rooms': looseRooms,
      'entries': [
        for (final space in spaces)
          if (space['address'] is Map)
            {
              'address': formatSpaceAddress(runtimeMap(space['address'])),
              'name':
                  space['title'] ??
                  runtimeMap(space['address'])['node'] ??
                  'Space',
              'kind': 'space',
            },
        for (final room in looseRooms)
          {
            'address': room['jid'],
            'name': room['name'] ?? room['jid'],
            'kind': 'room',
            'joinable': room['joinable'] != false,
          },
      ],
    };
    _rememberOffer(serverDomain, row);
    return row;
  }

  Future<dynamic> _remote(String method, Map<String, dynamic> args) async {
    if (method == 'remote.saved') {
      return _savedSpaces();
    }
    final address = _required(args, 'address');
    if (method == 'remote.lookup') {
      return _lookupAddress(address);
    }
    if (method == 'remote.browseServer') {
      final domain = serverDomainFromHost(address);
      return _browseServerRpc(domain);
    }
    if (_remoteBusy.containsKey(address)) {
      throw StateError('A request for this address is already in progress.');
    }
    final operation = Object();
    _remoteBusy[address] = operation;
    try {
      await _remoteRenewals[address];
      requireGeneration(context, _owner);
      final offer = _remoteOffers[address];
      if (method == 'remote.addEverything') {
        final domain = serverDomainFromHost(address);
        try {
          final outcome = runtimeMap(
            await _rpc('add_everything', {'domain': domain}),
          );
          if (context case final SessionRuntime session) {
            session.setServerUnreachable(domain, false);
          }
          await _refreshHome();
          return {
            ...outcome,
            'message': 'Added rooms and Spaces from $address.',
          };
        } on AccountChanged {
          rethrow;
        } catch (_) {
          if (context case final SessionRuntime session) {
            session.setServerUnreachable(domain, true);
          }
          rethrow;
        }
      }
      if (method == 'remote.removeServer') {
        final outcome = runtimeMap(
          await _rpc('remove_server', {
            'domain': serverDomainFromHost(address),
          }),
        );
        await _refreshHome();
        return {...outcome, 'message': 'Removed $address.'};
      }
      if (offer?['kind'] == 'room' ||
          const {
            'remote.join',
            'remote.leave',
            'remote.saveRoom',
            'remote.addChannel',
            'remote.forgetRoom',
            'remote.removeChannel',
          }.contains(method)) {
        return await _changeRemoteRoom(
          method == 'remote.addChannel'
              ? 'remote.saveRoom'
              : method == 'remote.removeChannel'
              ? 'remote.forgetRoom'
              : method,
          address,
          offer ?? {'name': args['name']},
        );
      }

      final space = args['space'] is Map
          ? runtimeMap(args['space'])
          : runtimeMap(offer?['space']).isNotEmpty
          ? runtimeMap(offer?['space'])
          : parseSpaceAddress(address);
      if (method == 'remote.syncSpace') {
        if (space == null) throw ArgumentError('Invalid Space address.');
        final service = '${space['service'] ?? ''}';
        final domain = service.isEmpty ? '' : serverDomainFromHost(service);
        try {
          final events = await _rpc('sync_space', {'space': space});
          if (domain.isNotEmpty && context is SessionRuntime) {
            (context as SessionRuntime).setServerUnreachable(domain, false);
          }
          await _refreshHome();
          return {'events': events};
        } on AccountChanged {
          rethrow;
        } catch (_) {
          if (domain.isNotEmpty && context is SessionRuntime) {
            (context as SessionRuntime).setServerUnreachable(domain, true);
          }
          rethrow;
        }
      }
      if (method == 'remote.forget' || method == 'remote.removeSpace') {
        if (space == null) throw ArgumentError('Invalid Space address.');
        final outcome = runtimeMap(
          await _rpc('remove_space', {'space': space}),
        );
        if (_unfollowIntents.containsKey(address)) {
          await _setUnfollowIntent(address, null);
        }
        _remoteRenewalStatus.remove(address);
        await _refreshHome();
        return {...outcome, 'message': 'Space removed from your saved list.'};
      }
      if (method == 'remote.unsubscribe' || method == 'remote.unfollowSpace') {
        if (space == null) throw ArgumentError('Invalid Space address.');
        if (method == 'remote.unfollowSpace') {
          final outcome = runtimeMap(
            await _rpc('unfollow_space', {'space': space}),
          );
          _remoteRenewalStatus.remove(address);
          await _refreshHome();
          return {...outcome, 'message': 'Unfollowed Space.'};
        }
        final existing = (await _savedSpaces())
            .where((r) => r['address'] == address)
            .firstOrNull;
        final intent = {
          'space': space,
          'subid': existing?['subid'],
          'hostDone': false,
        };
        final epoch = _remoteEpoch;
        await _setUnfollowIntent(address, intent);
        _requireRemoteSession(epoch);
        final message = await _finishUnfollow(address, intent, epoch);
        await _refreshHome();
        return {'message': message};
      }
      if (method == 'remote.follow' ||
          method == 'remote.followSpace' ||
          method == 'remote.addSpace') {
        if (offer?['kind'] != 'space' && space == null) {
          throw StateError('Look up the Space before following it.');
        }
        final resolved = space!;
        if (_unfollowIntents.containsKey(address)) {
          await _setUnfollowIntent(address, null);
        }
        final name = _optional(args['name'] ?? offer?['name']);
        final outcome = runtimeMap(
          method == 'remote.addSpace'
              ? await _rpc('add_space', {'space': resolved, 'name': ?name})
              : await _rpc('follow_space', {
                  'space': resolved,
                  'name': ?name,
                  'join_rooms': args['joinRooms'] == true,
                }),
        );
        _remoteRenewalStatus[address] = 'Following';
        await _refreshHome();
        return {
          ...outcome,
          'message': method == 'remote.addSpace'
              ? 'Added this Space.'
              : 'Following this Space.',
        };
      }
      throw UnsupportedError(method);
    } finally {
      if (identical(_remoteBusy[address], operation)) {
        _remoteBusy.remove(address);
      }
    }
  }

  Future<Map<String, dynamic>> _changeRemoteRoom(
    String method,
    String address,
    Map<String, dynamic> offer,
  ) async {
    final roomJid = bareJid(address);
    if (method == 'remote.forgetRoom') {
      await _rpc('remove_channel', {'room_jid': roomJid});
      _remoteNicks.remove(roomJid);
      await _refreshHome();
      return {'joined': false, 'message': 'Room removed.'};
    }
    if (method == 'remote.saveRoom' || method == 'remote.join') {
      await _rpc('add_channel', {
        'room_jid': roomJid,
        if (_optional(offer['name']) != null) 'name': _optional(offer['name']),
      });
      _remoteNicks[roomJid] = _nick;
      await _refreshHome();
      return {
        'joined': true,
        'message': method == 'remote.saveRoom'
            ? 'Room bookmark saved.'
            : 'Joined the room.',
      };
    }
    if (method == 'remote.leave') {
      final nick = _remoteNicks[roomJid] ?? _nick;
      await _rpc('leave_room', {'room_jid': roomJid, 'nick': nick});
      _remoteNicks.remove(roomJid);
      await _refreshHome();
      return {
        'joined': false,
        'message': 'Left the room. Your bookmark is retained.',
      };
    }
    throw ArgumentError('Unknown room action: $method');
  }
}
