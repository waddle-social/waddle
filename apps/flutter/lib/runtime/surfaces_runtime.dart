import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'package:crypto/crypto.dart' as crypto;
import 'package:flutter/foundation.dart' show kIsWeb;
import 'package:http/http.dart' as http;

import 'context.dart';
import 'session_runtime.dart';

part 'admin_runtime.dart';
part 'community_runtime.dart';
part 'extension_routes_runtime.dart';
part 'remote_communities_runtime.dart';
part 'remote_subscriptions.dart';

/// Presentation commands are translated into the shared Rust client's typed
/// verbs. Dart retains only account-fenced caches and UI projections.
class SurfaceRuntime {
  SurfaceRuntime(
    this.context, {
    http.Client? httpClient,
    String? gifProxyOrigin,
    bool? isWeb,
    Uri? webUri,
    String? Function()? readSessionId,
  }) : _http = httpClient ?? http.Client(),
       _gifProxyOrigin =
           gifProxyOrigin ??
           const String.fromEnvironment('WADDLE_GIF_PROXY_ORIGIN'),
       _isWeb = isWeb ?? kIsWeb,
       _webUri = webUri ?? Uri.base,
       _readSessionId = readSessionId;
  final RuntimeContext context;
  final http.Client _http;
  final String _gifProxyOrigin;
  final bool _isWeb;
  final Uri _webUri;
  final String? Function()? _readSessionId;
  Map<String, dynamic> _profile = {};
  bool _profileLoaded = false, _ownFullNameLocked = false, _disposed = false;
  final _avatars = <String, ({String id, Uint8List data})>{};
  int _avatarBytes = 0;
  final _forms = <String, Set<String>>{};
  Future<void> _storyReadWrite = Future.value();
  List<Map<String, dynamic>>? _commands;
  final _remoteOffers = <String, Map<String, dynamic>>{};
  final _remoteUnsaved = <String, Map<String, dynamic>>{};
  final _remoteBusy = <String, Object>{};
  int _remoteEpoch = 0;
  bool _remoteRenewed = false;
  Future<List<Map<String, dynamic>>>? _remoteRead;
  final _remoteRenewals = <String, Future<void>>{};
  final _remoteRenewalStatus = <String, String>{};
  final _remoteNicks = <String, String>{};
  final _roomRoutes = <String, Map<String, dynamic>>{};
  int _routeListRevision = 0;
  final _routePages = <(String, String), Map<String, Map<String, dynamic>>>{};
  List<Map<String, dynamic>> _packs = [];
  static final _commandOwner = Object();
  int get _owner => Zone.current[_commandOwner] as int? ?? context.generation;

  Future<dynamic> _rpc(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    final captured = _owner;
    requireGeneration(context, captured);
    final value = await context.rpc(method, args);
    requireGeneration(context, captured);
    if (_disposed) {
      throw StateError('This controller is closed.');
    }
    if (value == false) {
      throw StateError('The server refused the action.');
    }
    return value;
  }

  String _required(Map<String, dynamic> args, String key) {
    final value = args[key];
    if (value is! String || value.trim().isEmpty) {
      throw ArgumentError('Missing $key');
    }
    return value.trim();
  }

  String? _optional(dynamic value) =>
      value is String && value.trim().isNotEmpty ? value.trim() : null;
  String get _self => context.jid ?? (throw StateError('Sign in first.'));
  String get _nick =>
      '${context.session['xmppLocalpart'] ?? _self.split('@').first}';
  void _emitProfile() => context.emit('profile', Map.of(_profile));

  Future<dynamic> invoke(String method, Map<String, dynamic> args) => runZoned(
    () => _execute(method, args),
    zoneValues: {_commandOwner: context.generation},
  );

  Future<dynamic> _platform(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    final captured = _owner;
    requireGeneration(context, captured);
    final value = await context.platform(method, args);
    requireGeneration(context, captured);
    return value;
  }

  Future<void> _refreshHome() async {
    final captured = _owner;
    requireGeneration(context, captured);
    await context.refreshHome();
    requireGeneration(context, captured);
  }

  Future<dynamic> _execute(String method, Map<String, dynamic> args) async {
    if (_disposed) {
      throw StateError('This controller is closed.');
    }
    if (method.startsWith('remote.')) return _remote(method, args);
    if (method.startsWith('admin.')) return _admin(method, args);
    switch (method) {
      case 'calendar.issueSubscription':
        return _issueCalendarSubscription();
      case 'calendar.revokeSubscription':
        return {'status': 'unsupported'};
      case 'community.feed':
      case 'community.stories':
      case 'community.events':
      case 'community.post':
      case 'community.publishStory':
      case 'community.readStory':
      case 'community.storyReactions':
      case 'community.setStoryReactions':
      case 'community.createEvent':
      case 'community.editEvent':
      case 'community.rsvp':
      case 'community.cancelEvent':
        return _community(method, args);
      case 'planning.createRoom':
        final room = await _rpc('create_event_room', {
          'name': _required(args, 'name'),
          'private_room': args['private'] != false,
        });
        unawaited(_refreshHome().catchError((Object _) {}));
        return room;
      case 'planning.list':
        return _rpc('event_planning_items', {
          'room_jid': _required(args, 'room'),
        });
      case 'planning.save':
        return _rpc('event_planning_publish', {
          'room_jid': _required(args, 'room'),
          'item': runtimeMap(args['item']),
        });
      case 'planning.remove':
        return _rpc('event_planning_retract', {
          'room_jid': _required(args, 'room'),
          'item_id': _required(args, 'id'),
        });
      case 'threads.list':
        return _rpc('fetch_threads', {'opts': args});
      case 'threads.markRead':
        return _rpc('mark_inbox_read', {
          'partner_jid': _required(args, 'jid'),
          'thread_id': _required(args, 'threadId'),
        });
      case 'directory.search':
        final result = await _rpc('search_users', {
          'query': args['query'] ?? '',
        });
        if (result is! List) {
          throw StateError('The directory returned an invalid result.');
        }
        return runtimeRows(result)
            .map(
              (entry) => {
                'jid': entry['jid'],
                'name':
                    entry['display_name'] ??
                    entry['username'] ??
                    '${entry['jid']}'.split('@').first,
                'username': entry['username'],
              },
            )
            .toList();
      case 'profile.load':
        return _loadProfile(_optional(args['jid']));
      case 'profile.avatarBytes':
        return _avatar(bareJid(_required(args, 'jid')));
      case 'profile.save':
        return _saveProfile(args);
      case 'profile.avatar':
        return _publishAvatar(args['remove'] == true);
      case 'profile.mood':
        if (args['clear'] == true) {
          await _rpc('retract_mood');
        } else {
          await _rpc('publish_mood', {
            'kind': _required(args, 'kind'),
            'text': _optional(args['text']),
          });
        }
        _profile['mood'] = args['clear'] == true
            ? null
            : {'kind': args['kind'], 'text': _optional(args['text'])};
        _emitProfile();
        return null;
      case 'profile.activity':
        if (args['clear'] == true) {
          await _rpc('retract_activity');
        } else {
          await _rpc('publish_activity', {
            'general': _required(args, 'general'),
            'specific': _optional(args['specific'])
                ?.toLowerCase()
                .replaceAll(RegExp(r'[^a-z0-9]+'), '_')
                .replaceAll(RegExp(r'^_+|_+$'), ''),
            'text': _optional(args['text']),
          });
        }
        _profile['activity'] = args['clear'] == true
            ? null
            : {
                'general': args['general'],
                'specific': args['specific'],
                'text': _optional(args['text']),
              };
        _emitProfile();
        return null;
      case 'profile.tune':
        return _publishTune(args);
      case 'room.create':
        final name = _required(args, 'name');
        final localpart = name
            .toLowerCase()
            .replaceAll(RegExp(r'[^a-z0-9]+'), '-')
            .replaceAll(RegExp(r'^-+|-+$'), '');
        if (localpart.isEmpty) {
          throw ArgumentError('Choose a room name with letters or numbers.');
        }
        final jid = await _rpc('create_room', {
          'localpart': localpart,
          'nick': _nick,
          'patch': {
            'name': name,
            'description': _optional(args['description']),
            'forum': args['forum'] == true,
            'pin_permission': null,
          },
        });
        if (jid is! String || !jid.contains('@')) {
          throw StateError('The server did not return a room address.');
        }
        await _refreshHome();
        return {'jid': jid};
      case 'room.config':
        final config = runtimeMap(
          await _rpc('fetch_room_config', {'room_jid': _required(args, 'jid')}),
        );
        if (config.isEmpty) {
          throw StateError('The room settings could not be loaded.');
        }
        return {
          'name': config['name'],
          'description': config['description'],
          'forum': config['forum'],
          'membersOnly': config['members_only'],
          'publicRoom': config['public_room'],
          'moderated': config['moderated'],
          'pinPermission': config['pin_permission'],
        };
      case 'room.save':
        await _rpc('submit_room_config', {
          'room_jid': _required(args, 'jid'),
          'patch': {
            'name': args['name'],
            'description': args['description'],
            'forum': args['forum'],
            'pin_permission': args['pinPermission'],
          },
        });
        await _refreshHome();
        return null;
      case 'room.destroy':
        await _rpc('destroy_room', {
          'room_jid': _required(args, 'jid'),
          'reason': _optional(args['reason']),
        });
        await _refreshHome();
        return null;
      case 'room.affiliation':
        await _rpc('set_room_affiliation', {
          'room_jid': _required(args, 'jid'),
          'target_jid': _required(args, 'targetJid'),
          'affiliation': _required(args, 'affiliation'),
          'reason': _optional(args['reason']),
        });
        return null;
      case 'room.kick':
        await _rpc('kick_occupant', {
          'room_jid': _required(args, 'jid'),
          'nick': _required(args, 'nick'),
          'reason': _optional(args['reason']),
        });
        return null;
      case 'group.create':
        final input = args['members'];
        if (input is! List ||
            input.any((value) => value is! String || !value.contains('@'))) {
          throw ArgumentError('Choose group members.');
        }
        final members = <String>{_self, ...input.cast<String>().map(bareJid)};
        if (members.length < 2) {
          throw ArgumentError('Choose at least one other person.');
        }
        final room = await _rpc('create_group_dm', {
          'name': args['name'] ?? '',
          'member_jids': members.toList(),
        });
        if (room is! String || !room.contains('@')) {
          throw StateError('The server did not return a group address.');
        }
        await _rpc('join_room', {'room_jid': room, 'nick': _nick});
        await _refreshHome();
        return {'jid': room};
      case 'group.rename':
        await _rpc('rename_group_dm', {
          'room_jid': _required(args, 'jid'),
          'name': _optional(args['name']),
        });
        await _refreshHome();
        return null;
      case 'group.invite':
        await _rpc('invite_to_group_dm', {
          'room_jid': _required(args, 'jid'),
          'invitee_jid': _required(args, 'inviteeJid'),
          'history': args['fullHistory'] == true ? 'full' : 'from_join',
        });
        return null;
      case 'group.leave':
        await _rpc('leave_group_dm', {'room_jid': _required(args, 'jid')});
        await _refreshHome();
        return null;
      case 'stickers.load':
        return _loadStickers();
      case 'stickers.remove':
        await _rpc('retract_sticker_pack', {
          'pack_id': _required(args, 'packId'),
        });
        await _loadStickers();
        return null;
      case 'stickers.create':
        return _createStickers(args);
      case 'extensions.list':
      case 'extensions.items':
      case 'extensions.invoke':
        return _extensionRoute(method, args);
      case 'slash.list':
        _commands ??= runtimeRows(await _rpc('discover_extension_commands'));
        return _commands!
            .map(
              (command) => {
                'serviceJid': command['service_jid'],
                'node': command['node'],
                'name': command['name'],
                'scope': command['scope'],
                'composerPrefix': command['composer_prefix'],
                'inlineField': command['inline_field'],
                'composerExecute': command['composer_execute'],
              },
            )
            .toList();
      case 'slash.invoke':
        final service = _required(args, 'serviceJid'),
            node = _required(args, 'node');
        return _commandResult(
          await _rpc('invoke_extension_command', {
            'service_jid': service,
            'node': node,
            'room_jid': _optional(args['jid']),
          }),
          service,
          node,
        );
      case 'space.publishImage':
        final service = _required(args, 'service');
        final node = _required(args, 'node');
        final kind = _required(args, 'kind');
        final image = runtimeMap(args['image']);
        final url = '${image['url'] ?? ''}'.trim();
        if (url.isEmpty) throw ArgumentError('Missing image url');
        final mimeType =
            '${image['content_type'] ?? image['mimeType'] ?? 'image/png'}';
        final bytes = (image['bytes'] as num?)?.toInt() ?? 0;
        final id =
            '${image['id'] ?? crypto.sha256.convert(utf8.encode(url)).toString().substring(0, 16)}';
        await _rpc('publish_space_image', {
          'service': service,
          'node': node,
          'kind': kind,
          'image': {
            'url': url,
            'content_type': mimeType,
            'bytes': bytes,
            'id': id,
          },
        });
        await _refreshHome();
        if (context case final SessionRuntime session) {
          session.cacheSpaceImages(
            service,
            node,
            avatarUrl: kind == 'avatar' ? url : null,
            bannerUrl: kind == 'banner' ? url : null,
          );
        }
        return {'url': url, 'id': id};
      case 'space.retractImage':
        final service = _required(args, 'service');
        final node = _required(args, 'node');
        final kind = _required(args, 'kind');
        await _rpc('retract_space_image', {
          'service': service,
          'node': node,
          'kind': kind,
        });
        await _refreshHome();
        if (context case final SessionRuntime session) {
          session.cacheSpaceImages(
            service,
            node,
            clearAvatar: kind == 'avatar',
            clearBanner: kind == 'banner',
          );
        }
        return null;
      case 'space.linkRoom':
        await _rpc('publish_space_link', {
          'spaces_service_jid': _required(args, 'spacesServiceJid'),
          'space_node': _required(args, 'spaceNode'),
          'room_jid': bareJid(_required(args, 'roomJid')),
          'name': _required(args, 'name'),
        });
        await _refreshHome();
        return null;
      case 'space.unlinkRoom':
        await _rpc('retract_space_link', {
          'spaces_service_jid': _required(args, 'spacesServiceJid'),
          'space_node': _required(args, 'spaceNode'),
          'room_jid': bareJid(_required(args, 'roomJid')),
        });
        await _refreshHome();
        return null;
      case 'room.leaveHome':
        final roomJid = bareJid(_required(args, 'jid'));
        final name = _optional(args['name']);
        await _rpc('set_room_membership', {
          'room_jid': roomJid,
          'name': ?name,
          'membership': {'type': 'left'},
        });
        try {
          await _rpc('leave_room', {'room_jid': roomJid, 'nick': _nick});
        } catch (_) {
          // Membership state update holds even if room wasn't currently joined.
        }
        await _refreshHome();
        return {'left': true};
      case 'room.rejoinHome':
        final roomJid = bareJid(_required(args, 'jid'));
        final name = _optional(args['name']);
        final notifyMode = _optional(args['notifyMode']) ?? 'on_mention';
        await _rpc('set_room_membership', {
          'room_jid': roomJid,
          'name': ?name,
          'membership': {'type': 'joined', 'notify_mode': notifyMode},
        });
        await _rpc('join_room', {'room_jid': roomJid, 'nick': _nick});
        await _refreshHome();
        return {'left': false};
      case 'blocking.list':
        final blocked = await _rpc('fetch_block_list');
        final jids = [
          for (final entry in (blocked as List? ?? const []))
            if (entry is String && entry.trim().isNotEmpty) bareJid(entry),
        ]..sort();
        if (context case final SessionRuntime session) {
          session.replaceBlockedJids(jids);
        }
        return jids;
      case 'blocking.block':
        final target = bareJid(_required(args, 'jid'));
        await _rpc('block_jids', {
          'jids': [target],
        });
        if (context case final SessionRuntime session) {
          session.addBlockedJids([target]);
        }
        return {'blocked': target};
      case 'blocking.unblock':
        final target = bareJid(_required(args, 'jid'));
        await _rpc('unblock_jids', {
          'jids': [target],
        });
        if (context case final SessionRuntime session) {
          session.removeBlockedJids([target]);
        }
        return {'unblocked': target};
      case 'blocking.unblockAll':
        await _rpc('unblock_all');
        if (context case final SessionRuntime session) {
          session.clearBlockedJids();
        }
        return {'unblockedAll': true};
      case 'room.invite':
        final roomJid = bareJid(_required(args, 'jid'));
        final inviteeJid = bareJid(_required(args, 'inviteeJid'));
        final reason = _optional(args['reason']);
        await _rpc('invite_to_room', {
          'room_jid': roomJid,
          'invitee_jid': inviteeJid,
          'reason': ?reason,
        });
        return {'invited': inviteeJid};
      case 'room.declineInvite':
        final roomJid = bareJid(_required(args, 'roomJid'));
        final inviterJid = bareJid(_required(args, 'inviterJid'));
        final reason = _optional(args['reason']);
        await _rpc('decline_room_invitation', {
          'room_jid': roomJid,
          'inviter_jid': inviterJid,
          'reason': ?reason,
        });
        if (context case final SessionRuntime session) {
          session.removeInvitation(roomJid, inviterJid: inviterJid);
        }
        return {'declined': true};
      case 'room.acceptInvite':
        final roomJid = bareJid(_required(args, 'roomJid'));
        final inviterJid = _optional(args['inviterJid']);
        final password = _optional(args['password']);
        await _rpc('join_room', {
          'room_jid': roomJid,
          'nick': _nick,
          'password': ?password,
        });
        if (context case final SessionRuntime session) {
          session.removeInvitation(
            roomJid,
            inviterJid: inviterJid == null ? null : bareJid(inviterJid),
          );
        }
        await _refreshHome();
        return {'jid': roomJid};
      case 'link.preview':
        final targetUrl = _required(args, 'url');
        final raw = await _rpc('lookup_link_preview', {
          'scope_jid': bareJid(_required(args, 'scopeJid')),
          'url': targetUrl,
        });
        if (raw is! Map) return null;
        final outer = runtimeMap(raw);
        if (outer['preview'] is Map) {
          final preview = runtimeMap(outer['preview']);
          if (preview.isEmpty) {
            return {if (outer['status'] != null) 'status': outer['status']};
          }
          final imageMap = runtimeMap(preview['image']);
          final imageUrl =
              preview['imageUrl'] ?? preview['image_url'] ?? imageMap['url'];
          final siteName = preview['siteName'] ?? preview['site_name'];
          return {
            if (outer['status'] != null) 'status': outer['status'],
            if (preview['token'] != null) 'token': preview['token'],
            'url':
                preview['normalized_url'] ??
                preview['normalizedUrl'] ??
                preview['original_url'] ??
                preview['url'] ??
                targetUrl,
            if (preview['title'] != null) 'title': preview['title'],
            if (preview['description'] != null)
              'description': preview['description'],
            'imageUrl': ?imageUrl,
            'siteName': ?siteName,
          };
        }
        final imageMap = runtimeMap(outer['image']);
        final imageUrl =
            outer['imageUrl'] ?? outer['image_url'] ?? imageMap['url'];
        return {...outer, 'imageUrl': ?imageUrl};
      case 'slash.submit':
        return _submitCommand(args);
      case 'gif.search':
        return _gifSearch('${args['query'] ?? ''}');
      default:
        throw UnsupportedError('Unsupported application command: $method');
    }
  }

  Future<Map<String, dynamic>> _loadProfile(String? requested) async {
    final owner = bareJid(requested ?? _self);
    final isSelf = owner == _self;
    final isRemote =
        owner.split('@').last.toLowerCase() !=
        _self.split('@').last.toLowerCase();
    Map<String, dynamic> card = const {};
    var ownVcardLoaded = false;
    if (isSelf) {
      try {
        final own = await _rpc('fetch_own_vcard4');
        if (own is Map) {
          card = runtimeMap(own);
          ownVcardLoaded = true;
        }
      } on AccountChanged {
        rethrow;
      } on UnsupportedError {
        /* Fallback for test contexts that only mock fetch_vcard4. */
      }
      if (!ownVcardLoaded) {
        card = runtimeMap(await _rpc('fetch_vcard4', {'jid': owner}));
      }
    } else if (isRemote) {
      try {
        final remote = await _rpc('fetch_remote_vcard4', {'jid': owner});
        if (remote is Map) {
          card = runtimeMap(remote);
        } else {
          card = runtimeMap(await _rpc('fetch_vcard4', {'jid': owner}));
        }
      } on AccountChanged {
        rethrow;
      } catch (_) {
        card = runtimeMap(await _rpc('fetch_vcard4', {'jid': owner}));
      }
    } else {
      card = runtimeMap(await _rpc('fetch_vcard4', {'jid': owner}));
    }
    if (!isSelf) {
      // Peer photos use the same independent profile.avatarBytes lookup as
      // chat and the sidebar. A slow photo must not block the profile card.
      return {
        'jid': owner,
        'host': owner.split('@').last.toLowerCase(),
        'isRemote': isRemote,
        'fullName': card['full_name'] ?? owner.split('@').first,
        'nickname': card['nickname'],
        'pronouns': card['pronouns'],
        'note': card['note'],
        'url': card['url'],
      };
    }
    _ownFullNameLocked = ownVcardLoaded;
    final value = <String, dynamic>{
      'jid': owner,
      'host': owner.split('@').last.toLowerCase(),
      'isRemote': false,
      'fullName': card['full_name'],
      'fullNameManaged': ownVcardLoaded,
      'nickname': card['nickname'],
      'pronouns': card['pronouns'],
      'note': card['note'],
      'url': card['url'],
      'photoUri': card['photo_uri'],
    };
    try {
      final status = runtimeMap(
        await _rpc('fetch_user_pep_profile', {'jid': owner}),
      );
      final tune = runtimeMap(status['tune']);
      value.addAll({
        'mood': status['mood'],
        'activity': status['activity'],
        'tune': tune.isEmpty
            ? null
            : {...tune, 'lengthSeconds': tune['length_seconds']},
      });
    } on AccountChanged {
      rethrow;
    } catch (_) {
      /* Absent PEP status is not a profile failure. */
    }
    try {
      value['avatar'] = await _avatar(owner);
    } on AccountChanged {
      rethrow;
    } catch (_) {
      value['avatar'] = _profile['avatar'];
    }
    _profile = value;
    _profileLoaded = true;
    _emitProfile();
    return Map.of(value);
  }

  void _forgetAvatar(String owner) {
    _avatarBytes -= _avatars.remove(owner)?.data.length ?? 0;
  }

  Future<Uint8List?> _avatar(String owner) async {
    // Retain the advertised bytes for this request even if another lookup
    // evicts the entry before Rust confirms the content ID.
    final known = _avatars[owner];
    final result = await _rpc('request_avatar', {
      'jid': owner,
      'known_ids': [if (known != null) known.id],
    });
    if (result == null) {
      if (_avatars[owner] == known) _forgetAvatar(owner);
      return null;
    }
    final response = runtimeMap(result);
    final id = response['id'];
    if (id is! String) {
      throw StateError('The avatar response was invalid.');
    }
    final avatar = runtimeMap(response['avatar']);
    final bytes = avatar['data'];
    final Uint8List encoded;
    if (bytes is List) {
      if (bytes.length > 4 * 1024 * 1024) {
        throw StateError('This avatar is too large.');
      }
      encoded = Uint8List.fromList(bytes.cast<int>());
    } else if (known != null && id == known.id) {
      encoded = known.data;
    } else {
      throw StateError('The avatar response was missing its image.');
    }
    if (_avatars[owner] == known) {
      _forgetAvatar(owner);
      _avatars[owner] = (id: id, data: encoded);
      _avatarBytes += encoded.length;
      while (_avatars.length > 96 || _avatarBytes > 8 * 1024 * 1024) {
        _forgetAvatar(_avatars.keys.first);
      }
    }
    return encoded;
  }

  Future<void> _saveProfile(Map<String, dynamic> args) async {
    if (!_profileLoaded) {
      throw StateError('Load your profile before saving.');
    }
    final captured = context.generation;
    final previous = Map<String, dynamic>.of(_profile);
    final fields = <String, dynamic>{};
    for (final (key, limit) in [
      ('fullName', 160),
      ('nickname', 80),
      ('pronouns', 48),
      ('note', 500),
      ('url', 240),
    ]) {
      if (key == 'fullName' && _ownFullNameLocked) {
        fields['fullName'] = previous['fullName'];
        continue;
      }
      final value = _optional(args[key]);
      fields[key] = value?.substring(
        0,
        value.length > limit ? limit : value.length,
      );
    }
    _profile.addAll(fields);
    _emitProfile();
    try {
      await _rpc('publish_vcard4', {
        'vcard': {
          'full_name': _ownFullNameLocked
              ? previous['fullName']
              : fields['fullName'],
          'nickname': fields['nickname'],
          'pronouns': fields['pronouns'],
          'note': fields['note'],
          'url': fields['url'],
          'photo_uri': previous['photoUri'],
        },
      });
    } catch (_) {
      if (captured == context.generation) {
        _profile = previous;
        _emitProfile();
      }
      rethrow;
    }
  }

  Future<void> _publishAvatar(bool remove) async {
    if (remove) {
      await _rpc('disable_avatar');
      _forgetAvatar(_self);
      _profile['avatar'] = null;
      _emitProfile();
      return;
    }
    final value = await _platform('profile.pickAvatar');
    if (value == null) {
      return;
    }
    final image = runtimeMap(value);
    if (image['data'] is! List) {
      throw StateError('The selected image could not be read.');
    }
    await _rpc('publish_avatar', {
      'data': image['data'],
      'mime_type': image['media_type'] ?? image['mimeType'] ?? 'image/png',
      'width': image['width'],
      'height': image['height'],
    });
    _profile['avatar'] = Uint8List.fromList(
      (image['data'] as List).cast<int>(),
    );
    _emitProfile();
  }

  Future<void> _publishTune(Map<String, dynamic> args) async {
    if (args['clear'] == true) {
      await _rpc('retract_tune');
      _profile['tune'] = null;
      _emitProfile();
      return;
    }
    int? integer(dynamic value, int max) {
      if (value == null || value == '') {
        return null;
      }
      final parsed = value is num ? value.toInt() : int.tryParse('$value');
      if (parsed == null || parsed < 1 || parsed > max) {
        throw ArgumentError('Enter valid tune details.');
      }
      return parsed;
    }

    final tune = {
      'artist': _optional(args['artist']),
      'title': _optional(args['title']),
      'source': _optional(args['source']),
      'track': _optional(args['track']),
      'uri': _optional(args['uri']),
      'length_seconds': integer(
        args['lengthSeconds'] ?? args['length'],
        2147483647,
      ),
      'rating': integer(args['rating'], 10),
    };
    if (tune.values.every((value) => value == null)) {
      throw ArgumentError('Add tune details first.');
    }
    final uri = tune['uri'];
    if (uri != null && Uri.tryParse('$uri')?.hasScheme != true) {
      throw ArgumentError('Enter a complete tune link.');
    }
    await _rpc('publish_tune', {'tune': tune});
    _profile['tune'] = {...tune, 'lengthSeconds': tune['length_seconds']};
    _emitProfile();
  }

  Future<List<Map<String, dynamic>>> _loadStickers() async {
    final response = await _rpc('fetch_sticker_packs', {'owner_jid': null});
    if (response is! List) {
      throw StateError('Sticker packs could not be loaded.');
    }
    _packs = runtimeRows(response)
        .map(
          (pack) => <String, dynamic>{
            ...pack,
            'stickers': runtimeRows(pack['stickers']).indexed
                .map(
                  (entry) => {
                    'index': entry.$1,
                    ...entry.$2,
                    'url': (entry.$2['sources'] as List? ?? const [])
                        .whereType<String>()
                        .where((raw) {
                          final uri = Uri.tryParse(raw.trim());
                          return uri != null &&
                              uri.scheme == 'https' &&
                              uri.host.isNotEmpty &&
                              uri.userInfo.isEmpty;
                        })
                        .firstOrNull,
                  },
                )
                .toList(),
          },
        )
        .toList();
    context.emit('stickers', {'packs': _packs});
    return _packs;
  }

  Future<dynamic> _createStickers(Map<String, dynamic> args) async {
    final name = _required(args, 'name');
    final prepared = await _platform('stickers.prepare', args);
    if (prepared == null) {
      return null;
    }
    final pack = runtimeMap(prepared);
    if (pack['stickers'] is! List || (pack['stickers'] as List).isEmpty) {
      throw StateError('Choose at least one sticker.');
    }
    final id = await _rpc('publish_sticker_pack', {
      'pack': {
        ...pack,
        'id': '',
        'name': name,
        'summary': _optional(args['summary']),
      },
    });
    await _loadStickers();
    return {'id': id};
  }

  Future<List<Map<String, dynamic>>> _gifSearch(String query) async {
    final captured = _owner;
    requireGeneration(context, captured);
    final origin = _gifOrigin();
    late final http.Response response;
    try {
      response = await _http
          .get(
            origin
                .resolve('/api/giphy')
                .replace(
                  queryParameters: {
                    'limit': '24',
                    if (query.trim().isNotEmpty) 'q': query.trim(),
                  },
                ),
          )
          .timeout(const Duration(seconds: 15));
    } catch (_) {
      requireGeneration(context, captured);
      if (_disposed) {
        throw StateError('This controller is closed.');
      }
      throw StateError('GIF search is unavailable.');
    }
    requireGeneration(context, captured);
    if (_disposed) {
      throw StateError('This controller is closed.');
    }
    if (response.statusCode == 404 || response.statusCode == 503) {
      throw StateError('GIF search is not configured on this server.');
    }
    if (response.statusCode == 429) {
      throw StateError('GIF search is busy. Please try again shortly.');
    }
    if (response.statusCode < 200 || response.statusCode >= 300) {
      throw StateError('GIF search is unavailable.');
    }
    late final Map<String, dynamic> result;
    try {
      result = runtimeMap(jsonDecode(response.body));
    } on FormatException {
      throw StateError('The GIF search response was invalid.');
    }
    if (result['data'] is! List) {
      throw StateError('The GIF search response was invalid.');
    }
    return runtimeRows(result['data'])
        .map((gif) {
          final images = runtimeMap(gif['images']);
          return <String, dynamic>{
            'id': gif['id'],
            'title': gif['title'] ?? '',
            'previewUrl': runtimeMap(images['fixed_height_small'])['url'],
            'originalUrl': runtimeMap(images['original'])['url'],
          };
        })
        .where(
          (gif) =>
              gif['id'] is String &&
              gif['previewUrl'] is String &&
              gif['originalUrl'] is String,
        )
        .toList();
  }

  Uri _gifOrigin() {
    final configured = _gifProxyOrigin.trim();
    if (configured.isNotEmpty) {
      return _validGifOrigin(configured, originOnly: true);
    }
    if (_isWeb) {
      return _validGifOrigin(_webUri.toString());
    }
    final authOrigin = _validGifOrigin(
      '${context.session['serverOrigin'] ?? ''}',
    );
    return authOrigin.toString() == 'https://xmpp.waddle.social'
        ? Uri.parse('https://waddle.chat')
        : authOrigin;
  }

  Uri _validGifOrigin(String value, {bool originOnly = false}) {
    final uri = Uri.tryParse(value);
    if (uri == null ||
        (uri.scheme != 'https' && !(_isWeb && uri.scheme == 'http')) ||
        uri.host.isEmpty ||
        uri.userInfo.isNotEmpty ||
        originOnly &&
            (uri.path.isNotEmpty && uri.path != '/' ||
                uri.hasQuery ||
                uri.hasFragment)) {
      throw StateError('GIF search is not configured for this account.');
    }
    return Uri.parse(uri.origin);
  }

  Uri? _calendarOrigin() {
    final raw = '${context.session['serverOrigin'] ?? ''}';
    final uri = Uri.tryParse(raw);
    if (uri == null || uri.host.isEmpty || uri.userInfo.isNotEmpty) {
      return null;
    }
    if (uri.scheme == 'https' ||
        (uri.scheme == 'http' && _isLoopbackHost(uri.host))) {
      return Uri.parse(uri.origin);
    }
    return null;
  }

  bool _isLoopbackHost(String host) =>
      host == 'localhost' || host == '127.0.0.1' || host == '::1';

  bool _isAllowedCalendarFeedUrl(String value) {
    final uri = Uri.tryParse(value);
    if (uri == null || uri.host.isEmpty || uri.userInfo.isNotEmpty) {
      return false;
    }
    if (uri.scheme == 'https' || uri.scheme == 'webcal') return true;
    return uri.scheme == 'http' && _isLoopbackHost(uri.host);
  }

  Future<Map<String, dynamic>> _issueCalendarSubscription() async {
    final captured = _owner;
    requireGeneration(context, captured);
    final jid = _self;
    final origin = _calendarOrigin();
    if (origin == null) return {'status': 'unsupported'};
    final sid = _readSessionId?.call();
    final url = origin
        .resolve('/api/calendar/community-feed-url')
        .replace(
          queryParameters: {
            'community_jid': 'community.${jid.split('@').last}',
          },
        );
    final headers = <String, String>{
      'Accept': 'application/json',
      if (sid != null && sid.trim().isNotEmpty)
        'X-Waddle-Session-Id': sid.trim(),
    };
    late final http.Response response;
    try {
      response = await _http
          .get(url, headers: headers)
          .timeout(const Duration(seconds: 15));
    } catch (_) {
      requireGeneration(context, captured);
      if (_disposed) throw StateError('This controller is closed.');
      throw StateError('Could not reach the calendar service.');
    }
    requireGeneration(context, captured);
    if (_disposed) throw StateError('This controller is closed.');
    if (response.statusCode == 404 || response.statusCode == 501) {
      return {'status': 'unsupported'};
    }
    if (response.statusCode < 200 || response.statusCode >= 300) {
      throw StateError('Could not load the calendar subscription.');
    }
    final decoded = jsonDecode(response.body);
    if (decoded is! Map || decoded['url'] is! String) {
      throw StateError('The server returned an invalid calendar response.');
    }
    final feedUrl = decoded['url'] as String;
    if (!_isAllowedCalendarFeedUrl(feedUrl)) {
      throw StateError('The server returned an invalid calendar link.');
    }
    return {'status': 'available', 'url': feedUrl};
  }

  String _formKey(String service, String node, dynamic session) =>
      '$service\u0000$node\u0000${session ?? ''}';
  Map<String, dynamic> _commandResult(
    dynamic value,
    String service,
    String node,
  ) {
    final response = runtimeMap(value);
    if (response['status'] == null) {
      throw StateError('The extension returned an invalid response.');
    }
    final form = runtimeMap(response['form']);
    final fields = runtimeRows(
      form['fields'],
    ).where((field) => field['blocked'] != true).toList();
    _forms[_formKey(service, node, response['session_id'])] = fields
        .map((field) => '${field['name']}')
        .toSet();
    return {
      ...response,
      'sessionId': response['session_id'],
      'form': form.isEmpty
          ? null
          : {
              ...form,
              'fields': fields
                  .map(
                    (field) => {
                      ...field,
                      'type': field['field_type'] ?? field['type'],
                    },
                  )
                  .toList(),
            },
    };
  }

  Future<Map<String, dynamic>> _submitCommand(Map<String, dynamic> args) async {
    final service = _required(args, 'serviceJid'),
        node = _required(args, 'node');
    final allowed = _forms[_formKey(service, node, args['sessionId'])];
    if (allowed == null) {
      throw StateError('Open the extension form before submitting it.');
    }
    final fields = runtimeRows(args['fields']);
    if (fields.any((field) => !allowed.contains(field['name']))) {
      throw ArgumentError('The extension form changed. Open it again.');
    }
    return _commandResult(
      await _rpc('submit_extension_command_form', {
        'service_jid': service,
        'node': node,
        'session_id': args['sessionId'],
        'fields': fields,
        'action': args['action'] ?? 'complete',
        'room_jid': _optional(args['jid']),
      }),
      service,
      node,
    );
  }

  Future<void> onEvent(Map<String, dynamic> event) async {
    final data = runtimeMap(event['data']);
    if (event['type'] == 'presence') _remotePresenceEvent(data);
    if (event['type'] == 'remoteSpaceEvent') {
      unawaited(_refreshHome().catchError((Object _) {}));
    }
    if (event['type'] == 'avatarChanged') {
      final owner = data['jid'];
      if (owner is! String || _disposed || context.jid == null) {
        return;
      }
      final normalized = bareJid(owner);
      final removed = data['avatar_id'] == null;
      if (removed) _forgetAvatar(normalized);
      if (normalized != context.jid) {
        // Let visible consumers coalesce the new read. A removal needs none.
        context.emit('peerAvatar', {'jid': normalized, 'removed': removed});
        return;
      }
      if (removed) {
        _profile['avatar'] = null;
        _emitProfile();
      } else {
        try {
          final bytes = await _avatar(normalized);
          if (normalized == context.jid) {
            _profile['avatar'] = bytes;
            _emitProfile();
          }
        } on AccountChanged {
          rethrow;
        } catch (_) {
          /* Keep the last readable avatar on a transient failure. */
        }
      }
    }
  }

  void onAccountChanged() {
    remoteDisconnected();
    _remoteUnsaved.clear();
    _remoteBusy.clear();
    _profile = {};
    _profileLoaded = false;
    _ownFullNameLocked = false;
    _avatars.clear();
    _avatarBytes = 0;
    _forms.clear();
    _roomRoutes.clear();
    _routeListRevision++;
    _routePages.clear();
    _commands = null;
    _packs = [];
  }

  void dispose() {
    _disposed = true;
    _http.close();
    onAccountChanged();
  }
}
