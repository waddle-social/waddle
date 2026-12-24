import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:http/http.dart' as http;

import '../transport/transport.dart';
import 'context.dart';
import 'conversation_runtime.dart';
import 'name_cache.dart';
import 'remote_media_policy.dart';
import 'session_auth.dart';
import 'storage.dart';
import 'account_presence.dart';
import 'surfaces_runtime.dart';

part 'session_accounts.dart';
part 'session_admin.dart';

typedef PlatformInvoker =
    Future<dynamic> Function(String method, Map<String, dynamic> args);

/// An independent app owner. Neither Flutter widget lifetimes nor an Android
/// application graph own this account, its stores, or its XMPP connection.
class SessionRuntime implements RuntimeContext {
  SessionRuntime({
    required this.transportFactory,
    required this.storage,
    required AuthGateway auth,
    this.authForServer,
    required PlatformInvoker platformInvoker,
    this.rawEventObserver,
    this.accountChangedObserver,
    http.Client? discoveryClient,
    this.followedSpacesPathForAccount,
    Uri? initialServer,
    bool initiallyVisible = true,
    Duration Function(int attempt)? reconnectDelay,
    Future<void> Function(Duration duration)? delay,
    DateTime Function()? now,
  }) : _auth = auth,
       _discoveryClient = discoveryClient,
       _server = initialServer ?? HttpAuthGateway.defaultBaseUri,
       _visible = initiallyVisible,
       _platformInvoker = platformInvoker,
       _reconnectDelay = reconnectDelay ?? _backoff,
       _delay = delay ?? Future<void>.delayed,
       _now = now ?? DateTime.now {
    nameResolver = DisplayNameResolver(
      this,
      onUpdated: () {
        conversations.refreshDisplayNames();
        _emitHome();
      },
      now: _now,
    );
    conversations = ConversationRuntime(this, names: nameResolver);
    surfaces = SurfaceRuntime(
      this,
      readSessionId: () => _credentials?['session_id'] as String?,
    );
  }
  final Future<RustTransport> Function() transportFactory;
  final RuntimeStorage storage;
  final http.Client? _discoveryClient;
  final Future<String?> Function(String serverOrigin, String bareJid)?
  followedSpacesPathForAccount;
  AuthGateway _auth;
  AuthGateway get auth => _auth;
  final AuthGateway Function(Uri)? authForServer;
  Uri _server;
  String _serverKey(String key) => _server == HttpAuthGateway.defaultBaseUri
      ? key
      : 'server:${_server.origin}:$key';

  final PlatformInvoker _platformInvoker;
  final void Function(Map<String, dynamic>)? rawEventObserver;
  final void Function()? accountChangedObserver;
  final Duration Function(int) _reconnectDelay;
  final Future<void> Function(Duration) _delay;
  final DateTime Function() _now;
  late final DisplayNameResolver nameResolver;
  late final ConversationRuntime conversations;
  late final SurfaceRuntime surfaces;
  final _events = StreamController<Map<String, dynamic>>.broadcast();
  final _snapshots = <String, Map<String, dynamic>>{};
  StreamSubscription<Map<String, dynamic>>? _transportEvents, _platformEvents;
  RustTransport? _transport, _retiringTransport;
  Future<void>? _retirement, _connecting, _disposeFuture;
  Future<void> _demandTail = Future<void>.value();
  Future<void> _disconnectFuture = Future<void>.value();
  bool _visible,
      _deliveryResolved = false,
      _pushEnabled = false,
      _backgroundDemand = false,
      _callDemand = false,
      _poolKeepAlive = false,
      _poolPaused = false;
  final _demandLeases = <Object, int>{};
  Map<String, dynamic>? _credentials;
  Map<String, dynamic> _session = {'state': 'loading'};
  Map<String, dynamic> _persistent = {};
  final Map<String, dynamic> _preferences = {
    'theme': 'system',
    'timeline': 'chat',
    'wallpaperColors': false,
    'notificationsEnabled': true,
    'messageSoundsEnabled': true,
    'readReceiptsEnabled': true,
    'stayConnected': null,
  };
  final _channels = <Map<String, dynamic>>[];
  final _spaces = <Map<String, dynamic>>[];
  final _spaceImages = <String, Map<String, String?>>{};
  final _spaceNames = <String, String>{};
  final _followedSpaces = <Map<String, dynamic>>[];
  final _serverDisplayNames = <String, String>{};
  final _unreachableServers = <String>{};
  final _blockedJids = <String>{};
  final _invitations = <Map<String, dynamic>>[];
  final _administeredTenants = <String>[];
  final _activities = <String, Map<String, dynamic>>{};
  final _inbox = <String, Map<String, dynamic>>{};
  final _presence = <String, Map<String, dynamic>>{};
  final _notify = <String, String>{};
  final _joined = <String>{};
  final _joinRequests = <String, Future<dynamic>>{};
  List<Map<String, dynamic>> _providers = [];
  Future<void>? _startFuture,
      _restoreFuture,
      _refreshFuture,
      _discoveryTransportLock;
  Future<void> _storageTail = Future<void>.value();
  Future<void> _lifecycleTail = Future<void>.value();
  Timer? _reconnect, _connectTimeout, _ping;
  int _generation = 0, _connectionEpoch = 0, _loginTicket = 0, _retry = 0;
  bool _closing = false,
      _disposed = false,
      _settled = false,
      _canManage = false,
      _connected = false,
      _disconnectNotified = true,
      _cleanupComplete = false;
  String _resource = '';

  Stream<Map<String, dynamic>> get events => _events.stream;
  bool get isConnected => _connected;
  @override
  RustTransport? get transport => _transport;
  @override
  String? get jid => _session['jid'] as String?;
  @override
  int get generation => _generation;
  @override
  Map<String, dynamic> get preferences => _preferences;
  @override
  Map<String, dynamic> get session => _session;
  @override
  Map<String, dynamic> get persistent => _persistent;

  @override
  void emit(String topic, Map<String, dynamic> data) {
    if (_disposed) {
      return;
    }
    // One-shot events must not be replayed when switching accounts.
    if (topic != 'navigate' && topic != 'peerAvatar') {
      _snapshots[topic] = data;
    }
    _events.add({'topic': topic, 'data': data, 'generation': _generation});
  }

  late final _accountPresence = AccountPresence(
    request: (method, args) => rpc(method, args),
    changed: (value) => emit('presence', value),
  );

  String get serverOrigin => _server.origin;
  bool get isSignedIn => _session['state'] == 'ready' && jid != null;
  String get connectionState =>
      _snapshots['connection']?['state'] as String? ?? 'idle';
  bool get hasActiveCall => _callDemand;
  String? get activeCallState => _snapshots['call']?['state'] as String?;
  Map<String, Map<String, dynamic>> get snapshots => {
    for (final entry in _snapshots.entries) entry.key: Map.of(entry.value),
  };

  int get totalUnread {
    final home = _snapshots['home'];
    if (home == null) return 0;
    var total = 0;
    for (final listKey in const ['rooms', 'dmPeers']) {
      for (final row in runtimeRows(home[listKey])) {
        total += (row['unread'] as num?)?.toInt() ?? 0;
        total += (row['threadUnread'] as num?)?.toInt() ?? 0;
      }
    }
    return total;
  }

  Future<void> suspendConnection() {
    _poolKeepAlive = false;
    _poolPaused = true;
    return _applyDemand();
  }

  Future<void> resumeConnection({bool keepAlive = false}) {
    _poolPaused = false;
    _poolKeepAlive = keepAlive;
    return _applyDemand();
  }

  void setPoolKeepAlive(bool keepAlive) {
    _poolKeepAlive = keepAlive;
    if (keepAlive) _poolPaused = false;
    _queueDemand();
  }

  void attachPlatformEvents(Stream<Map<String, dynamic>> events) {
    unawaited(_platformEvents?.cancel());
    _platformEvents = events.listen(
      (event) {
        if (_disposed) {
          return;
        }
        final eventGeneration = event['generation'];
        if (eventGeneration is int && eventGeneration != generation) {
          return;
        }
        final topic = event['topic'];
        if (topic is String) {
          final data = runtimeMap(event['data']);
          if (topic == 'delivery') {
            _deliveryResolved = data['resolved'] == true;
            _pushEnabled = data['pushEnabled'] == true;
            _backgroundDemand = data['stayConnected'] == true;
            _queueDemand();
          } else if (topic == 'call') {
            _callDemand =
                data['signaling'] == true ||
                [
                  'incoming',
                  'outgoing',
                  'connecting',
                  'active',
                ].contains(data['state']);
            _accountPresence.call(_callDemand);
            _queueDemand();
          }
          emit(topic, data);
        }
      },
      onError: (_) => emit('error', {
        'message': 'A device operation could not be completed.',
      }),
    );
  }

  bool get connectionWanted =>
      !_poolPaused &&
      (_visible ||
          _poolKeepAlive ||
          !_deliveryResolved ||
          !_pushEnabled ||
          _backgroundDemand ||
          _callDemand ||
          _demandLeases.containsValue(generation));

  Future<void> onVisibility(bool visible) {
    if (visible && !_visible) _accountPresence.interaction();
    _visible = visible;
    return _applyDemand();
  }

  Future<void> effectiveBackgroundDemand(
    bool enabled, {
    bool? pushEnabled,
    bool resolved = true,
  }) {
    _backgroundDemand = enabled;
    _deliveryResolved = resolved;
    if (pushEnabled != null) {
      _pushEnabled = pushEnabled;
    }
    return _applyDemand();
  }

  void _queueDemand() {
    unawaited(
      _applyDemand().catchError((Object error) {
        if (error is AccountChanged) {
          return;
        }
        emit('error', {
          'message':
              'The previous connection could not close safely. Try reconnecting again.',
        });
      }),
    );
  }

  Future<void> _applyDemand() {
    final operation = _demandTail.catchError((Object _) {}).then((_) async {
      if (_disposed || _closing || _credentials == null) {
        return;
      }
      if (!connectionWanted) {
        if (_transport == null &&
            _connecting == null &&
            _retirement == null &&
            _retiringTransport == null &&
            _reconnect == null &&
            _connectTimeout == null) {
          return;
        }
        final captured = generation;
        _connectionEpoch++;
        _connected = false;
        await _notifyDisconnected(captured);
        await _retire();
        requireGeneration(this, captured);
        emit('connection', {'state': 'paused'});
      } else if (_transport == null) {
        await _connect();
      }
    });
    _demandTail = operation;
    return operation;
  }

  Future<T> withConnectionDemand<T>(
    Future<T> Function() action, {
    bool waitForConnection = true,
    Duration readyTimeout = const Duration(seconds: 20),
  }) async {
    if (_disposed || _closing || _credentials == null) {
      throw StateError('Sign in first.');
    }
    final captured = generation;
    final lease = Object();
    _demandLeases[lease] = captured;
    try {
      _queueDemand();
      if (waitForConnection) {
        await _waitForConnection(captured, readyTimeout);
      }
      requireGeneration(this, captured);
      final value = await action();
      requireGeneration(this, captured);
      return value;
    } finally {
      _demandLeases.remove(lease);
      await _applyDemand();
    }
  }

  Future<void> _waitForConnection(int captured, Duration timeout) async {
    if (_connected && _transport != null) {
      return;
    }
    final done = Completer<void>();
    late final StreamSubscription<Map<String, dynamic>> subscription;
    subscription = events.listen(
      (event) {
        if (done.isCompleted) {
          return;
        }
        if (event['generation'] != captured || _disposed) {
          done.completeError(const AccountChanged());
        } else if (event['topic'] == 'connection' &&
            runtimeMap(event['data'])['state'] == 'ready') {
          done.complete();
        }
      },
      onDone: () {
        if (!done.isCompleted) {
          done.completeError(const AccountChanged());
        }
      },
    );
    try {
      await done.future.timeout(timeout);
    } finally {
      await subscription.cancel();
    }
  }

  Future<void> start() => _startFuture ??= _start();
  Future<void> _start() async {
    emit('session', _session);
    try {
      final createAuth = authForServer;
      if (createAuth != null) {
        final origin = await storage.read('serverOrigin');
        if (_disposed) return;
        if (origin != null) {
          _selectAuth(HttpAuthGateway.serverOrigin(origin), createAuth);
        }
      }
      final storedPrefs = await storage.read('preferences');
      if (_disposed) {
        return;
      }
      if (storedPrefs != null) {
        _preferences.addAll(runtimeMap(jsonDecode(storedPrefs)));
      }
      _emitPreferences();
      _resource = await storage.read('resource') ?? '';
      if (_resource.isEmpty) {
        final random = Random.secure();
        _resource =
            'waddle-flutter-${List.generate(8, (_) => random.nextInt(16).toRadixString(16)).join()}';
        await storage.write('resource', _resource);
      }
      if (_disposed) {
        return;
      }
      await restore();
    } catch (_) {
      if (!_disposed) {
        _session = {
          'state': 'error',
          'message': 'Could not read the saved account. Please try again.',
        };
        emit('session', _session);
      }
    }
  }

  Future<void> restore() =>
      _restoreFuture ??= _restore().whenComplete(() => _restoreFuture = null);
  Future<void> _restore() async {
    final ticket = ++_loginTicket;
    final captured = generation;
    try {
      _session = {'state': 'loading'};
      emit('session', _session);
      final id = await storage.read(_serverKey('session'));
      if (!_currentLogin(ticket, captured)) {
        return;
      }
      if (id == null || id.isEmpty) {
        await _signOut(revoke: false);
        return;
      }
      final value = await auth.session(id);
      if (!_currentLogin(ticket, captured)) {
        return;
      }
      if (value == null || value['is_expired'] == true) {
        await _signOut(revoke: false);
        return;
      }
      await _adopt(value);
    } catch (_) {
      if (_currentLogin(ticket, captured)) {
        _session = {
          'state': 'error',
          'message':
              'Could not restore your session. Check your connection and try again.',
        };
        emit('session', _session);
      }
    }
  }

  bool _currentLogin(int ticket, int captured) =>
      !_disposed && ticket == _loginTicket && captured == generation;

  Future<void> _adopt(Map<String, dynamic> credentials) {
    final ticket = _loginTicket;
    final captured = generation;
    final operation = _lifecycleTail.catchError((Object _) {}).then((_) async {
      if (!_currentLogin(ticket, captured)) {
        return;
      }
      try {
        await _adoptAccount(credentials, ticket, captured);
      } catch (_) {
        if (!_disposed && ticket == _loginTicket) {
          _session = {
            'state': 'error',
            'message':
                'Could not save your account securely. Please try again.',
          };
          emit('session', _session);
        }
        rethrow;
      }
    });
    _lifecycleTail = operation;
    return operation;
  }

  Future<void> _adoptAccount(
    Map<String, dynamic> credentials,
    int ticket,
    int previousGeneration,
  ) async {
    final id = credentials['session_id'];
    final owner = credentials['jid'];
    if (id is! String ||
        id.isEmpty ||
        owner is! String ||
        !owner.contains('@') ||
        credentials['xmpp_websocket_url'] is! String) {
      throw const AuthFailure();
    }
    await _retire();
    if (!_currentLogin(ticket, previousGeneration)) {
      return;
    }
    _generation++;
    final captured = generation;
    _credentials = Map.of(credentials);
    final stored = await storage.read(_serverKey('account:${bareJid(owner)}'));
    if (_disposed || generation != captured) {
      return;
    }
    _persistent = stored == null ? {} : runtimeMap(jsonDecode(stored));
    _session = {
      'state': 'ready',
      'jid': bareJid(owner),
      'username': credentials['username'] ?? owner.split('@').first,
      'xmppLocalpart': credentials['xmpp_localpart'] ?? owner.split('@').first,
      'resource': _resource,
      'fullJid': '${bareJid(owner)}/$_resource',
      if (authForServer != null || auth is HttpAuthGateway)
        'serverOrigin': authForServer != null
            ? _server.origin
            : (auth as HttpAuthGateway).baseUri.origin,
      if (storage is AccountKeyStorage) 'canSwitchAccounts': true,
    };
    _clearAccountProjections();
    conversations.onAccountChanged();
    surfaces.onAccountChanged();
    accountChangedObserver?.call();
    await storage.write(_serverKey('session'), id);
    if (_disposed || generation != captured) {
      return;
    }
    emit('session', _session);
    _emitPreferences();
    _emitHome();
    _queueDemand();
  }

  Future<void> _connect() {
    final pending = _connecting;
    if (pending != null) {
      return pending;
    }
    late final Future<void> operation;
    operation = _connectNow().whenComplete(() {
      if (identical(_connecting, operation)) {
        _connecting = null;
      }
    });
    _connecting = operation;
    return operation;
  }

  Future<void> _connectNow() async {
    if (_disposed || _closing || _credentials == null || !connectionWanted) {
      return;
    }
    _reconnect?.cancel();
    final captured = generation;
    final epoch = ++_connectionEpoch;
    _connected = false;
    _canManage = false;
    _emitHome();
    emit('connection', {
      'state': _retry == 0 ? 'connecting' : 'reconnecting',
      'attempt': _retry,
    });
    try {
      await _transportEvents?.cancel();
      _transportEvents = null;
      await _closeTransport();
      if (_disposed || generation != captured || epoch != _connectionEpoch) {
        return;
      }
      final next = await transportFactory();
      if (_disposed || generation != captured || epoch != _connectionEpoch) {
        await _closeTransport(next);
        return;
      }
      _transport = next;
      _transportEvents = next.events.listen(
        (event) {
          if (_disposed ||
              captured != generation ||
              epoch != _connectionEpoch ||
              next != _transport) {
            return;
          }
          unawaited(
            _event(event, captured, next, epoch).catchError((Object _) {
              if (captured == generation &&
                  !_disposed &&
                  epoch == _connectionEpoch &&
                  identical(next, _transport)) {
                emit('error', {
                  'message':
                      'Could not update the conversation. Please try again.',
                });
              }
            }),
          );
        },
        onError: (_) => _scheduleReconnect(captured, epoch, source: next),
        onDone: () => _scheduleReconnect(captured, epoch, source: next),
      );
      final credential = _credentials!;
      final spacesPath = await followedSpacesPathForAccount?.call(
        _server.origin,
        bareJid('${credential['jid']}'),
      );
      if (_disposed ||
          generation != captured ||
          epoch != _connectionEpoch ||
          !identical(next, _transport)) {
        return;
      }
      await next.rpc('connect', {
        'server_url': credential['xmpp_websocket_url'],
        'jid': credential['jid'],
        'access_token': credential['session_id'],
        'resource': _resource,
        'resumable': false,
        if (spacesPath != null && spacesPath.isNotEmpty)
          'followed_spaces_path': spacesPath,
      });
      if (!_connected && captured == generation && epoch == _connectionEpoch) {
        _connectTimeout?.cancel();
        _connectTimeout = Timer(
          const Duration(seconds: 20),
          () => _scheduleReconnect(captured, epoch, source: next),
        );
      }
    } catch (_) {
      if (_retiringTransport != null) {
        rethrow;
      }
      _scheduleReconnect(captured, epoch);
    }
  }

  Future<void> _notifyDisconnected(int captured) {
    if (_disconnectNotified) return _disconnectFuture;
    _accountPresence.disconnect();
    surfaces.remoteDisconnected();
    _disconnectNotified = true;
    final event = {'type': 'disconnected', 'data': <String, dynamic>{}};
    rawEventObserver?.call(event);
    _disconnectFuture = conversations.onEvent(event).catchError((Object error) {
      if (!_disposed &&
          !_closing &&
          captured == generation &&
          error is! AccountChanged) {
        emit('error', {
          'message': 'Could not save pending messages. Please try again.',
        });
      }
    });
    return _disconnectFuture;
  }

  void _scheduleReconnect(int captured, int epoch, {RustTransport? source}) {
    if (_disposed ||
        _closing ||
        captured != generation ||
        epoch != _connectionEpoch ||
        source != null && !identical(source, _transport) ||
        _credentials == null ||
        _reconnect?.isActive == true) {
      return;
    }
    _connectTimeout?.cancel();
    _connectTimeout = null;
    final reconnectEpoch = ++_connectionEpoch;
    _connected = false;
    _ping?.cancel();
    unawaited(_notifyDisconnected(captured));
    if (!connectionWanted) return;
    final delay = _reconnectDelay(_retry++);
    emit('connection', {
      'state': 'reconnecting',
      'attempt': _retry,
      'nextDelayMs': delay.inMilliseconds,
    });
    _reconnect = Timer(delay, () {
      _reconnect = null;
      unawaited(
        _resumeConnection(captured, reconnectEpoch).catchError((Object error) {
          if (error is AccountChanged) {
            return;
          }
          emit('error', {
            'message':
                'The previous connection could not close safely. Try reconnecting again.',
          });
        }),
      );
    });
  }

  Future<void> _resumeConnection(int captured, int epoch) async {
    await _disconnectFuture;
    final pending = _connecting;
    if (pending != null) await pending;
    if (_disposed ||
        _closing ||
        captured != generation ||
        epoch != _connectionEpoch ||
        _credentials == null ||
        !connectionWanted ||
        _connected) {
      return;
    }
    await _connect();
  }

  Future<void> _event(
    Map<String, dynamic> event,
    int captured,
    RustTransport source,
    int epoch,
  ) async {
    if (captured != generation ||
        _disposed ||
        !identical(source, _transport) ||
        epoch != _connectionEpoch) {
      return;
    }
    final type = event['type'];
    final raw = runtimeMap(event['data']);
    final wrapped =
        raw['message'] ?? raw['presence'] ?? raw['entry'] ?? raw['event'];
    final data = wrapped is Map ? runtimeMap(wrapped) : raw;
    final payload = event['data'];
    final normalized = <String, dynamic>{
      'type': type,
      'data': payload is List
          ? payload
          : payload is String &&
                (type == 'deliveryAcked' || type == 'deliveryFailed')
          ? {'stanza_id': payload}
          : data,
    };
    if (type == 'connected') _disconnectNotified = false;
    if (type != 'disconnected') rawEventObserver?.call(normalized);
    switch (type) {
      case 'connected':
        _connected = true;
        _retry = 0;
        _reconnect?.cancel();
        _reconnect = null;
        _connectTimeout?.cancel();
        _connectTimeout = null;
        _persistent.remove('conversationUnreadCounts');
        _presence.clear();
        _joined.clear();
        _joinRequests.clear();
        emit('connection', {'state': 'ready'});
        try {
          await _accountPresence.connected();
        } catch (_) {
          _scheduleReconnect(captured, epoch, source: source);
          return;
        }
        _requireEventOwner(captured, source, epoch);
        unawaited(surfaces.renewRemoteSubscriptions());
        await conversations.onEvent(normalized);
        _requireEventOwner(captured, source, epoch);
        await refreshHome();
        _requireEventOwner(captured, source, epoch);
        final joins =
            _channels
                .where(
                  (room) =>
                      room['autojoin'] != false && room['has_left'] != true,
                )
                .map((room) => '${room['room_jid']}')
                .toSet()
              ..addAll(
                (_persistent['joinedRooms'] as List? ?? []).cast<String>(),
              )
              ..removeAll(_blockedRoomJoins);
        for (var index = 0; index < joins.length; index += 4) {
          await Future.wait(
            joins.skip(index).take(4).map((room) async {
              await rpc('join_room', {
                'room_jid': room,
                'nick': _session['xmppLocalpart'],
              });
              _requireEventOwner(captured, source, epoch);
            }),
          );
        }
        _persistent['joinedRooms'] = _joined.toList();
        await persist();
        _requireEventOwner(captured, source, epoch);
        _emitHome();
        _ping?.cancel();
        _ping = Timer.periodic(const Duration(seconds: 180), (_) {
          if (_connected &&
              captured == generation &&
              epoch == _connectionEpoch &&
              identical(source, _transport)) {
            unawaited(
              rpc('ping_server').catchError((Object _) {
                _scheduleReconnect(captured, epoch, source: source);
                return null;
              }),
            );
          }
        });
        return;
      case 'disconnected':
        _scheduleReconnect(captured, epoch, source: source);
        return;
      case 'authenticationFailed':
        await _signOut(revoke: false);
        return;
      case 'statusPreferenceChanged':
        await _accountPresence.adopt(data);
        break;
      case 'pubsub':
        if (data['node'] == 'urn:waddle:status-preference:0' &&
            (data['from'] == null || data['from'] == jid)) {
          await _accountPresence.refresh();
        }
        break;
      case 'presence':
        final from = data['from'];
        if (from is String) {
          if (data['presence_type'] == 'unavailable' ||
              data['presence_type'] == 'error') {
            _presence.remove(from);
            if ((data['muc_status_codes'] as List? ?? []).contains(110)) {
              _joined.remove(bareJid(from));
            }
          } else {
            if ((data['muc_status_codes'] as List? ?? []).contains(110)) {
              _joined.add(bareJid(from));
            }
            _presence[from] = data;
          }
          _emitHome();
        }
      case 'inboxPush':
        _ingestInbox(data);
        conversations.onInboxChanged();
        _emitHome();
      case 'message':
        if (data['inbox_push'] is Map) {
          _ingestInbox(runtimeMap(data['inbox_push']));
          conversations.onInboxChanged();
        }
        _messagePreview(data);
        _emitHome();
      case 'error':
        if (data['code'] == 'resync_required') {
          _scheduleReconnect(captured, epoch, source: source);
          return;
        }
        emit('error', {
          'message': 'The connection reported an error. Please try again.',
        });
      case 'blockListChanged':
        final change = runtimeMap(data['change'] ?? data);
        switch (change['type']) {
          case 'blocked':
            addBlockedJids(
              (change['jids'] as List? ?? const []).whereType<String>(),
            );
          case 'unblocked':
            removeBlockedJids(
              (change['jids'] as List? ?? const []).whereType<String>(),
            );
          case 'unblocked_all':
            clearBlockedJids();
        }
      case 'mucInvitation':
        final evt = data['type'] is String ? data : runtimeMap(data['event']);
        if (evt['type'] == 'invited') {
          final inv = runtimeMap(evt['invitation']);
          final room = bareJid('${inv['room'] ?? ''}');
          final inviter = bareJid('${inv['inviter'] ?? ''}');
          if (room.isNotEmpty) {
            _invitations.removeWhere(
              (row) => row['room'] == room && row['inviter'] == inviter,
            );
            final roomRow = _channels
                .where((c) => bareJid('${c['room_jid'] ?? ''}') == room)
                .firstOrNull;
            final continuation = inv['continuation'];
            _invitations.add({
              'room': room,
              'inviter': inviter,
              'name': roomRow?['name'] ?? room.split('@').first,
              if (inv['reason'] is String &&
                  (inv['reason'] as String).isNotEmpty)
                'reason': inv['reason'],
              if (inv['password'] is String &&
                  (inv['password'] as String).isNotEmpty)
                'password': inv['password'],
              if (continuation == true || continuation is Map)
                'continuation': true,
              if (continuation is Map &&
                  continuation['thread'] is String &&
                  (continuation['thread'] as String).isNotEmpty)
                'continuationThread': continuation['thread'],
            });
            _emitHome();
          }
        } else if (evt['type'] == 'declined') {
          final decline = runtimeMap(evt['decline']);
          final room = bareJid('${decline['room'] ?? ''}');
          final invitee = bareJid('${decline['invitee'] ?? ''}');
          if (room.isNotEmpty) {
            emit('invitationDeclined', {
              'room': room,
              'invitee': invitee,
              if (decline['reason'] is String) 'reason': decline['reason'],
            });
          }
        }
      case 'activityChanged':
        final target = data['jid'];
        if (target is String && target.contains('@')) {
          final key = bareJid(target);
          final activity = data['activity'];
          if (activity is Map && activity.isNotEmpty) {
            _activities[key] = Map<String, dynamic>.from(activity);
          } else {
            _activities.remove(key);
          }
          _emitHome();
        }
      default:
        break;
    }
    await conversations.onEvent(normalized);
    _requireEventOwner(captured, source, epoch);
    await surfaces.onEvent(normalized);
  }

  void _requireEventOwner(int captured, RustTransport source, int epoch) {
    requireGeneration(this, captured);
    if (_disposed ||
        !identical(source, _transport) ||
        epoch != _connectionEpoch) {
      throw const AccountChanged();
    }
  }

  @override
  Future<dynamic> rpc(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    final current = _transport;
    if (current == null || _credentials == null) {
      throw StateError('Connect to your account first.');
    }
    final captured = generation;
    if (method == 'admin_channels_delete' || method == 'admin_spaces_delete') {
      return _deleteAdminResource(current, captured, method, args);
    }
    if (method == 'join_room') {
      final room = bareJid('${args['room_jid'] ?? ''}');
      if (room.isEmpty) {
        throw ArgumentError('A room address is required.');
      }
      if (_blockedRoomJoins.contains(room)) {
        throw StateError('This room is no longer available.');
      }
      if (_joined.contains(room)) {
        return null;
      }
      final existing = _joinRequests[room];
      if (existing != null) {
        return existing;
      }
      late final Future<dynamic> operation;
      operation = _invokeTransport(current, captured, method, args)
          .then((value) {
            if (_blockedRoomJoins.contains(room)) return value;
            _joined.add(room);
            _persistent['joinedRooms'] = _joined.toList();
            unawaited(persist().catchError((Object _) {}));
            _emitHome();
            return value;
          })
          .whenComplete(() {
            if (identical(_joinRequests[room], operation)) {
              _joinRequests.remove(room);
            }
          });
      _joinRequests[room] = operation;
      return operation;
    }
    final value = await _invokeTransport(current, captured, method, args);
    if (method == 'leave_room') {
      _joined.remove(bareJid('${args['room_jid'] ?? ''}'));
      _persistent['joinedRooms'] = _joined.toList();
      await persist();
    }
    return value;
  }

  Future<dynamic> _invokeTransport(
    RustTransport current,
    int captured,
    String method,
    Map<String, dynamic> args,
  ) async {
    final result = await current.rpc(method, args);
    if (_disposed || captured != generation || current != _transport) {
      throw const AccountChanged();
    }
    return result;
  }

  @override
  Future<dynamic> platform(
    String method, [
    Map<String, dynamic> args = const {},
  ]) {
    if (method.startsWith('call.')) {
      return withConnectionDemand(
        () => _invokePlatform(method, args),
        waitForConnection: method != 'call.hangup' && method != 'call.decline',
      );
    }
    return _invokePlatform(method, args);
  }

  Future<dynamic> _invokePlatform(
    String method,
    Map<String, dynamic> args,
  ) async {
    final captured = generation;
    final result = await _platformInvoker(method, {
      ...args,
      'generation': captured,
    });
    if (_disposed || generation != captured) {
      throw const AccountChanged();
    }
    return result;
  }

  @override
  Future<void> persist() {
    final owner = jid;
    if (owner == null) {
      return Future.value();
    }
    final captured = generation;
    final encoded = jsonEncode(_persistent);
    final write = _storageTail.catchError((Object _) {}).then((_) async {
      if (!_disposed && captured == generation && jid == owner) {
        await storage.write(_serverKey('account:$owner'), encoded);
      }
    });
    _storageTail = write;
    return write;
  }

  @override
  Future<void> refreshHome() {
    final current = _refreshFuture;
    if (current != null) {
      return current;
    }
    late final Future<void> operation;
    operation = _refreshHome().whenComplete(() {
      if (identical(_refreshFuture, operation)) {
        _refreshFuture = null;
      }
    });
    _refreshFuture = operation;
    return operation;
  }

  Future<void> _refreshHome() async {
    final captured = generation;
    final previouslyDeleted = _blockedRoomJoins;
    final topology = runtimeMap(await rpc('discover_topology'));
    requireGeneration(this, captured);
    if (topology['channels'] is! List) {
      throw StateError('The room list could not be loaded.');
    }
    final spaces = runtimeRows(topology['spaces'])
      ..sort(
        (a, b) => '${a['name']}'.toLowerCase().compareTo(
          '${b['name']}'.toLowerCase(),
        ),
      );
    _spaces
      ..clear()
      ..addAll(spaces);
    _spaceNames.clear();
    for (final space in spaces) {
      if (space case {
        'id': String id,
        'name': String name,
      } when name.trim().isNotEmpty) {
        _spaceNames[id] = name;
      }
      final service = space['service_jid'];
      final id = space['id'];
      if (service is String && id is String) {
        final key = '$service|$id';
        final avatar = space['avatar_url'] as String?;
        final banner = space['banner_url'] as String?;
        if (avatar != null || banner != null) {
          _spaceImages[key] = {'avatarUrl': avatar, 'bannerUrl': banner};
        } else if (!_spaceImages.containsKey(key)) {
          try {
            final imgs = runtimeMap(
              await rpc('space_images', {'service': service, 'node': id}),
            );
            requireGeneration(this, captured);
            _spaceImages[key] = {
              'avatarUrl': imgs['avatar_url'] as String?,
              'bannerUrl': imgs['banner_url'] as String?,
            };
          } on AccountChanged {
            rethrow;
          } catch (_) {
            /* Absent space media metadata falls back cleanly. */
          }
        }
      }
    }
    try {
      final followed = runtimeRows(await rpc('followed_spaces'));
      requireGeneration(this, captured);
      _followedSpaces
        ..clear()
        ..addAll(followed);
    } on AccountChanged {
      rethrow;
    } catch (_) {
      /* Followed spaces lookup is best-effort. */
    }
    _channels
      ..clear()
      ..addAll(runtimeRows(topology['channels']));
    final domainsToResolve = <String>{};
    if (jid != null && jid!.contains('@')) {
      domainsToResolve.add(jid!.split('@').last.toLowerCase());
    }
    for (final s in _spaces) {
      final svc = s['service_jid'] as String?;
      if (svc != null && svc.isNotEmpty) {
        domainsToResolve.add(_domainFromHost(svc));
      }
    }
    for (final fs in _followedSpaces) {
      final svc = runtimeMap(fs['address'])['service'] as String?;
      if (svc != null && svc.isNotEmpty) {
        domainsToResolve.add(_domainFromHost(svc));
      }
    }
    for (final ch in _channels) {
      final room = '${ch['room_jid'] ?? ''}';
      if (room.contains('@')) {
        domainsToResolve.add(_domainFromHost(room.split('@').last));
      }
    }
    for (final domain in domainsToResolve) {
      if (_serverDisplayNames.containsKey(domain)) continue;
      try {
        final name = await rpc('server_display_name', {'domain': domain});
        requireGeneration(this, captured);
        if (name is String && name.trim().isNotEmpty) {
          _serverDisplayNames[domain] = name.trim();
        }
      } on AccountChanged {
        rethrow;
      } catch (_) {
        /* Server display name falls back to domain. */
      }
    }
    final rediscovered = previouslyDeleted.intersection(
      _channels.map((row) => bareJid('${row['room_jid']}')).toSet(),
    );
    if (rediscovered.isNotEmpty) {
      _persistent['adminDeletedRooms'] =
          (_blockedRoomJoins..removeAll(rediscovered)).toList();
      await persist();
      requireGeneration(this, captured);
    }
    _settled = true;
    _emitHome();
    try {
      final inbox = runtimeMap(
        await rpc('fetch_inbox', {
          'read_filter': 'all',
          'message_content': 'include',
        }),
      );
      requireGeneration(this, captured);
      for (final entry in runtimeRows(inbox['conversations'])) {
        _ingestInbox(entry);
      }
      conversations.onInboxChanged();
      _emitHome();
    } on AccountChanged {
      rethrow;
    } catch (_) {
      emit('error', {
        'message': 'Unread messages could not be refreshed. Please try again.',
      });
    }
    try {
      _canManage = await rpc('is_community_owner') == true;
      _emitHome();
    } on AccountChanged {
      rethrow;
    } catch (_) {
      _canManage = false;
      _emitHome();
    }
    for (final method in ['fetch_user_bookmarks', 'fetch_dm_bookmarks']) {
      try {
        for (final item in runtimeRows(await rpc(method))) {
          final owner = item['room_jid'] ?? item['peer_jid'] ?? item['jid'];
          if (owner is String && item['notify_mode'] is String) {
            _notify[bareJid(owner)] = item['notify_mode'] as String;
          }
        }
      } on AccountChanged {
        rethrow;
      } catch (_) {
        /* An absent bookmark node has protocol-defined defaults. */
      }
    }
    try {
      final blocked = await rpc('fetch_block_list');
      requireGeneration(this, captured);
      if (blocked is List) {
        _blockedJids
          ..clear()
          ..addAll(
            blocked
                .whereType<String>()
                .map((j) => j.trim())
                .where((j) => j.isNotEmpty)
                .map(bareJid),
          );
      }
    } on AccountChanged {
      rethrow;
    } catch (_) {
      /* Older servers or test stubs may not implement XEP-0191 fetch_block_list. */
    }
    try {
      final tenants = await rpc('administered_tenants');
      requireGeneration(this, captured);
      if (tenants is List) {
        _administeredTenants
          ..clear()
          ..addAll(
            tenants
                .whereType<String>()
                .map((d) => _domainFromHost(d))
                .where((d) => d.isNotEmpty)
                .toSet()
              ..removeWhere((d) => d.isEmpty),
          );
      }
    } on AccountChanged {
      rethrow;
    } catch (_) {
      /* Servers without delegated tenant administration ignore this RPC. */
    }
    _emitHome();
  }

  static String? messagePreviewText(Map<String, dynamic> message) {
    if (message['is_retracted'] == true ||
        message['replaces_id'] != null ||
        message['retracts_id'] != null ||
        message['moderation_target_id'] != null ||
        message['reaction_target_id'] != null) {
      return null;
    }
    final rawBody = message['body'];
    final trimmed = rawBody is String ? rawBody.trim() : '';
    if (trimmed.isNotEmpty) {
      return rawBody as String;
    }
    final files = runtimeRows(message['shared_files']);
    if (files.isNotEmpty) {
      final first = files.first;
      final mime = '${first['media_type'] ?? first['mimeType'] ?? ''}'
          .toLowerCase();
      final name = '${first['name'] ?? ''}'.trim();
      if (mime.startsWith('image/')) return 'Photo';
      if (mime.startsWith('video/')) return 'Video';
      if (mime.startsWith('audio/')) return 'Audio';
      return name.isNotEmpty ? 'File: $name' : 'Attachment';
    }
    final oob = '${message['oob_url'] ?? ''}'.trim();
    if (oob.isNotEmpty) {
      return 'Attachment';
    }
    final previews = runtimeRows(message['link_previews']);
    if (previews.isNotEmpty) {
      final title = '${previews.first['title'] ?? ''}'.trim();
      if (title.isNotEmpty) return title;
      final url = '${previews.first['original_url'] ?? ''}'.trim();
      if (url.isNotEmpty) return url;
    }
    return null;
  }

  static bool hasDisplayableMessageContent(Map<String, dynamic> message) {
    if (messagePreviewText(message) != null) return true;
    final subject = '${message['subject'] ?? ''}'.trim();
    if (subject.isNotEmpty) return true;
    if (message['pin_event'] is Map) return true;
    return false;
  }

  void _ingestInbox(Map<String, dynamic> entry) {
    if (entry.containsKey('thread') && !entry.containsKey('thread_id')) {
      entry = {...entry, 'thread_id': entry['thread']};
    }
    final preview = entry['preview'];
    if ((preview is! String || preview.trim().isEmpty) &&
        entry['shared_files'] != null) {
      final derived = messagePreviewText(entry);
      if (derived != null) {
        entry = {...entry, 'preview': derived};
      }
    }
    final partner = entry['partner'];
    if (partner is! String) {
      return;
    }
    final key = '${bareJid(partner)}\u0000${entry['thread_id'] ?? ''}';
    final previous = _inbox[key];
    if ((previous?['last_updated'] as num? ?? -1) >
        (entry['last_updated'] as num? ?? -1)) {
      return;
    }
    _inbox[key] = Map.of(entry);
    if (entry['thread_id'] == null) {
      _persistent['conversationUnreadCounts'] = {
        ...runtimeMap(_persistent['conversationUnreadCounts']),
        bareJid(partner): (entry['unread'] as num?)?.toInt() ?? 0,
      };
    }
    if (entry['kind'] == 'direct') {
      final peers = <String>{
        ...(_persistent['directPeers'] as List? ?? []).cast<String>(),
        bareJid(partner),
      };
      _persistent['directPeers'] = peers.toList();
      unawaited(persist().catchError((Object _) {}));
    }
  }

  void _messagePreview(Map<String, dynamic> message) {
    final from = '${message['from'] ?? ''}';
    final preview = messagePreviewText(message);
    if (from.isEmpty || preview == null) {
      return;
    }
    final room = message['message_type'] == 'groupchat';
    final partner = room || bareJid(from) != jid
        ? bareJid(from)
        : bareJid('${message['to'] ?? ''}');
    if (partner.isEmpty) {
      return;
    }
    final key = '$partner\u0000';
    final old = _inbox[key] ?? {};
    _inbox[key] = {
      ...old,
      'partner': partner,
      'kind': room ? 'muc' : 'direct',
      'preview': preview,
      'author': from,
      'last_updated':
          DateTime.tryParse(
            '${message['timestamp'] ?? ''}',
          )?.millisecondsSinceEpoch ??
          _now().millisecondsSinceEpoch,
    };
    if (!room) {
      _persistent['directPeers'] = <String>{
        ...(_persistent['directPeers'] as List? ?? []).cast<String>(),
        partner,
      }.toList();
      unawaited(persist().catchError((Object _) {}));
    }
  }

  void replaceBlockedJids(Iterable<String> jids) {
    _blockedJids
      ..clear()
      ..addAll(jids.map(bareJid));
    _emitHome();
  }

  void addBlockedJids(Iterable<String> jids) {
    _blockedJids.addAll(jids.map(bareJid));
    _emitHome();
  }

  void removeBlockedJids(Iterable<String> jids) {
    _blockedJids.removeAll(jids.map(bareJid));
    _emitHome();
  }

  void clearBlockedJids() {
    _blockedJids.clear();
    _emitHome();
  }

  void removeInvitation(String roomJid, {String? inviterJid}) {
    final normalizedRoom = bareJid(roomJid);
    final normalizedInviter = inviterJid == null ? null : bareJid(inviterJid);
    _invitations.removeWhere(
      (row) =>
          row['room'] == normalizedRoom &&
          (normalizedInviter == null || row['inviter'] == normalizedInviter),
    );
    _emitHome();
  }

  static String _domainFromHost(String host) {
    final lower = host.trim().toLowerCase();
    for (final prefix in const ['spaces.', 'muc.', 'conference.', 'rooms.']) {
      if (lower.startsWith(prefix)) {
        final rest = lower.substring(prefix.length);
        if (rest.contains('.')) return rest;
      }
    }
    return lower;
  }

  void setServerUnreachable(String domain, bool unreachable) {
    final normalized = _domainFromHost(domain);
    final changed = unreachable
        ? _unreachableServers.add(normalized)
        : _unreachableServers.remove(normalized);
    if (changed) _emitHome();
  }

  void _emitHome() {
    final peopleByJid = <String, Map<String, dynamic>>{};
    final occupants = <String, List<Map<String, dynamic>>>{};
    final confirmedRooms = <String>{};
    for (final entry in _presence.entries) {
      final value = entry.value;
      final from = entry.key;
      final room = bareJid(from);
      if (_connected &&
          (value['muc_status_codes'] as List? ?? []).contains(110)) {
        confirmedRooms.add(room);
      }
      final inRoom =
          value['muc_jid'] != null ||
          value['muc_role'] != null ||
          value['muc_affiliation'] != null;
      if (inRoom) {
        occupants.putIfAbsent(room, () => []).add(value);
      }
      final personJid = inRoom ? value['muc_jid'] as String? : from;
      if (personJid == null || !personJid.contains('@')) {
        continue;
      }
      final real = bareJid(personJid);
      final hats = runtimeRows(value['hats']);
      if (real == jid || hats.any((hat) => '${hat['uri']}'.contains('bot'))) {
        continue;
      }
      final name = inRoom ? from.split('/').last : real.split('@').first;
      final muji = runtimeMap(value['muji']);
      final live = muji.isNotEmpty && muji['preparing'] != true;
      final previous = peopleByJid[real];
      peopleByJid[real] = {
        'jid': real,
        'name': previous?['name'] ?? name,
        'show': value['show'] ?? 'available',
        'inHuddle': previous?['inHuddle'] == true || live,
        'huddleRoomJid': live ? room : previous?['huddleRoomJid'],
        'activity': ?_activities[real],
      };
    }
    final people = peopleByJid.values.toList()
      ..sort(
        (a, b) => '${a['name']}'.toLowerCase().compareTo(
          '${b['name']}'.toLowerCase(),
        ),
      );
    final homeDomain = jid != null && jid!.contains('@')
        ? jid!.split('@').last.toLowerCase()
        : null;
    Map<String, dynamic> row(Map<String, dynamic> channel) {
      final room = bareJid('${channel['room_jid']}');
      final domain = room.contains('@')
          ? _domainFromHost(room.split('@').last)
          : homeDomain;
      final inbox = _inbox['$room\u0000'] ?? {};
      final members = occupants[room] ?? [];
      final huddle = members
          .where(
            (person) =>
                runtimeMap(person['muji']).isNotEmpty &&
                runtimeMap(person['muji'])['preparing'] != true,
          )
          .toList();
      return {
        'jid': room,
        'name':
            channel['bookmark_name'] ??
            channel['name'] ??
            room.split('@').first,
        'description': channel['description'],
        'communityName': ?_spaceNames[channel['space_id']],
        'spaceId': ?channel['space_id'],
        'domain': ?domain,
        'hasLeft': channel['has_left'] == true,
        'membersOnly': channel['members_only'],
        'pinPermission': channel['pin_permission'],
        'groupDm': channel['is_group_dm'] == true,
        'forum': channel['channel_type'] == 'forum',
        'unread': inbox['unread'] ?? 0,
        'preview': inbox['preview'],
        'lastUpdated': inbox['last_updated'],
        'muted': _notify[room] == 'never',
        'threadUnread': _inbox.values
            .where(
              (entry) =>
                  bareJid('${entry['partner']}') == room &&
                  entry['thread_id'] != null,
            )
            .fold<int>(
              0,
              (sum, entry) => sum + ((entry['unread'] as num?)?.toInt() ?? 0),
            ),
        'here': _joined.contains(room)
            ? members
                  .where((person) => bareJid('${person['muc_jid']}') != jid)
                  .length
            : null,
        'live': huddle.isNotEmpty,
        'video': huddle.any(
          (person) => runtimeMap(person['muji'])['video'] == true,
        ),
        'huddle': huddle
            .map(
              (person) => {
                'name': '${person['from']}'.split('/').last,
                'jid': person['muc_jid'],
              },
            )
            .toList(),
      };
    }

    final activeChannels = _channels.where((c) => c['has_left'] != true);
    final leftChannels = _channels.where((c) => c['has_left'] == true);
    final activeRooms = activeChannels.map(row).toList();
    final leftRooms = leftChannels.map(row).toList();

    final seenSpaceKeys = <String>{};
    final spaceRows = <Map<String, dynamic>>[];
    void addSpace({
      required String id,
      required String serviceJid,
      required String name,
      String? description,
      String? avatarUrl,
      String? bannerUrl,
      List<String> followedRoomJids = const [],
    }) {
      final key = '$serviceJid|$id';
      if (!seenSpaceKeys.add(key)) return;
      final domain = _domainFromHost(serviceJid);
      final cached = _spaceImages[key];
      final roomJids = <String>{
        for (final r in activeRooms)
          if (r['spaceId'] == id &&
              (r['domain'] == null || r['domain'] == domain))
            r['jid'] as String,
        ...followedRoomJids,
      }.toList();
      final unread = activeRooms
          .where((r) => roomJids.contains(r['jid']))
          .fold<int>(
            0,
            (sum, r) =>
                sum +
                ((r['unread'] as num?)?.toInt() ?? 0) +
                ((r['threadUnread'] as num?)?.toInt() ?? 0),
          );
      spaceRows.add({
        'id': id,
        'serviceJid': serviceJid,
        'domain': domain,
        'name': name,
        'description': ?description,
        'avatarUrl': cached?['avatarUrl'] ?? avatarUrl,
        'bannerUrl': cached?['bannerUrl'] ?? bannerUrl,
        'remote': homeDomain != null && domain != homeDomain,
        'isOwner': _canManage && (homeDomain == null || domain == homeDomain),
        'roomJids': roomJids,
        'unread': unread,
      });
    }

    for (final s in _spaces) {
      final id = s['id'];
      final svc = s['service_jid'];
      final name = s['name'];
      if (id is String && svc is String && name is String) {
        addSpace(
          id: id,
          serviceJid: svc,
          name: name,
          description: s['description'] as String?,
          avatarUrl: s['avatar_url'] as String?,
          bannerUrl: s['banner_url'] as String?,
        );
      }
    }
    for (final fs in _followedSpaces) {
      final addr = runtimeMap(fs['address']);
      final svc = addr['service'];
      final node = addr['node'];
      if (svc is String && node is String) {
        final roomJids = [
          for (final r in runtimeRows(fs['rooms']))
            if (r['jid'] is String) bareJid(r['jid'] as String),
        ];
        addSpace(
          id: node,
          serviceJid: svc,
          name: '${fs['name'] ?? node}',
          followedRoomJids: roomJids,
        );
      }
    }

    final domainSet = <String>{
      ?homeDomain,
      for (final s in spaceRows) s['domain'] as String,
      for (final r in activeRooms)
        if (r['domain'] is String && r['groupDm'] != true)
          r['domain'] as String,
      ..._unreachableServers,
    };
    final orderedDomains = <String>[
      ?homeDomain,
      ...domainSet.where((d) => d != homeDomain).toList()..sort(),
    ];
    final servers = [
      for (final domain in orderedDomains)
        {
          'domain': domain,
          'name':
              _serverDisplayNames[domain] ??
              (domain == homeDomain
                  ? (_spaceNames.values.firstOrNull ?? domain)
                  : domain),
          'isHome': domain == homeDomain,
          'unreachable': _unreachableServers.contains(domain),
          'unread': activeRooms
              .where((r) => r['domain'] == domain)
              .fold<int>(
                0,
                (sum, r) =>
                    sum +
                    ((r['unread'] as num?)?.toInt() ?? 0) +
                    ((r['threadUnread'] as num?)?.toInt() ?? 0),
              ),
        },
    ];

    final dmPeers =
        (_persistent['directPeers'] as List? ?? [])
            .cast<String>()
            .where((peer) => peer != jid)
            .map((peer) {
              final peerBare = bareJid(peer);
              final inbox = _inbox['$peerBare\u0000'] ?? {};
              return <String, dynamic>{
                'jid': peer,
                'name': peopleByJid[peer]?['name'] ?? peer.split('@').first,
                'unread': inbox['unread'] ?? 0,
                'preview': inbox['preview'],
                'lastUpdated': inbox['last_updated'],
                'show': peopleByJid[peer]?['show'],
                'muted': _notify[peer] == 'never',
                'activity': ?_activities[peerBare],
              };
            })
            .toList()
          ..sort(
            (a, b) => ((b['lastUpdated'] as num?)?.toInt() ?? 0).compareTo(
              (a['lastUpdated'] as num?)?.toInt() ?? 0,
            ),
          );
    emit('home', {
      'communityName': ?_spaceNames.values.firstOrNull,
      'homeDomain': ?homeDomain,
      'settled': _settled,
      'canCreate': _canManage || _administeredTenants.isNotEmpty,
      'isCommunityOwner': _canManage,
      'administeredTenants': List<String>.of(_administeredTenants),
      'servers': servers,
      'spaces': spaceRows,
      'rooms': activeRooms,
      'leftRooms': leftRooms,
      'confirmedRooms': confirmedRooms.toList(),
      'people': people,
      'dmPeers': dmPeers,
      'blockedJids': _blockedJids.toList()..sort(),
      'invitations': List<Map<String, dynamic>>.of(_invitations),
    });
    emit('activity', {
      'entries': _inbox.values
          .where((entry) => (entry['unread'] as num? ?? 0) > 0)
          .map(
            (entry) => {
              'jid': entry['partner'],
              'name': '${entry['partner']}'.split('@').first,
              'body': entry['preview'],
              'threadId': ?entry['thread_id'],
              'unread': entry['unread'],
              'group': entry['kind'] == 'muc',
            },
          )
          .toList(),
    });
  }

  void _selectAuth(Uri server, AuthGateway Function(Uri) create) {
    if (server == _server) return;
    final previous = _auth;
    _auth = create(server);
    _server = server;
    if (previous is ClosableAuthGateway) {
      (previous as ClosableAuthGateway).close();
    }
  }

  Future<void>? _serverChange, _accountTransition;

  Future<void> _changeServer(String address) async {
    final create = authForServer;
    if (create == null ||
        session['state'] != 'signedOut' ||
        _accountTransition != null) {
      throw StateError('Sign out before changing servers.');
    }
    final selected = HttpAuthGateway.serverOrigin(address);
    emit('login', {'state': 'loading'});
    final ticket = ++_loginTicket;
    final captured = generation;
    final operation = _lifecycleTail.catchError((Object _) {}).then((_) async {
      if (!_currentLogin(ticket, captured)) return;
      await storage.write('serverOrigin', selected.toString());
      if (!_currentLogin(ticket, captured)) return;
      _selectAuth(selected, create);
      _providers = [];
      _session = {..._session, 'serverOrigin': selected.origin};
      emit('session', _session);
    });
    _serverChange = _lifecycleTail = operation;
    try {
      await operation;
    } finally {
      if (identical(_serverChange, operation)) _serverChange = null;
    }
    if (_currentLogin(ticket, captured)) await _loadProviders();
  }

  Future<void> _loadProviders() async {
    final ticket = ++_loginTicket;
    final captured = generation;
    emit('login', {'state': 'loading'});
    try {
      final providers = await auth.providers();
      if (!_currentLogin(ticket, captured)) {
        return;
      }
      _providers = providers;
      emit('login', {
        'state': 'providers',
        'providers': providers
            .map(
              (provider) => {
                'id': provider['id'],
                'name':
                    provider['display_name'] ??
                    provider['name'] ??
                    provider['id'],
              },
            )
            .toList(),
      });
    } catch (_) {
      if (_currentLogin(ticket, captured)) {
        emit('login', {
          'state': 'failed',
          'error': 'Could not load sign-in providers. Please try again.',
        });
      }
    }
  }

  Future<void> _login(String provider) async {
    final ticket = ++_loginTicket;
    final captured = generation;
    try {
      final started = await auth.startDevice(provider);
      if (!_currentLogin(ticket, captured)) {
        return;
      }
      final code = started['device_code'];
      if (code is! String || started['user_code'] is! String) {
        throw const AuthFailure();
      }
      final interval = Duration(
        seconds: max(1, (started['interval'] as num?)?.toInt() ?? 5),
      );
      final expiry = _now().add(
        Duration(seconds: (started['expires_in'] as num?)?.toInt() ?? 600),
      );
      final uri = Uri.tryParse(
        '${started['verification_uri_complete'] ?? started['verification_uri'] ?? ''}',
      );
      if (uri == null || !['http', 'https'].contains(uri.scheme)) {
        throw const AuthFailure();
      }
      emit('login', {'state': 'verifying', 'code': started['user_code']});
      await platform('link.open', {'url': uri.toString()});
      while (_currentLogin(ticket, captured)) {
        await _delay(interval);
        if (!_currentLogin(ticket, captured)) {
          return;
        }
        if (!_now().isBefore(expiry)) {
          throw const AuthFailure();
        }
        Map<String, dynamic> polled;
        try {
          polled = await auth.pollDevice(code);
        } on AuthFailure catch (failure) {
          if (failure.transient) {
            continue;
          }
          rethrow;
        }
        if (!_currentLogin(ticket, captured)) {
          return;
        }
        if (polled['status'] != 'complete') {
          continue;
        }
        final id = polled['session_id'];
        if (id is! String || id.isEmpty) {
          throw const AuthFailure();
        }
        emit('login', {'state': 'completing'});
        final value = await auth.session(id);
        if (!_currentLogin(ticket, captured)) {
          return;
        }
        if (value == null || value['is_expired'] == true) {
          throw const AuthFailure();
        }
        await _adopt(value);
        return;
      }
    } catch (_) {
      if (_currentLogin(ticket, captured)) {
        emit('login', {
          'state': 'failed',
          'error': 'Sign-in could not be completed. Please try again.',
        });
      }
    }
  }

  Future<void> _setPreference(String key, dynamic value) async {
    const allowed = {
      'theme',
      'timeline',
      'serversView',
      'wallpaperColors',
      'notificationsEnabled',
      'messageSoundsEnabled',
      'readReceiptsEnabled',
      'stayConnected',
      'mediaDisabledServers',
      'mediaDisabledConversations',
    };
    if (!allowed.contains(key)) {
      throw ArgumentError('Unknown preference: $key');
    }
    var normalizedValue = value;
    if (key == 'mediaDisabledServers' || key == 'mediaDisabledConversations') {
      if (value is! List || value.any((entry) => entry is! String)) {
        throw ArgumentError('A list of strings is required');
      }
      final entries = value.cast<String>();
      normalizedValue = key == 'mediaDisabledServers'
          ? (entries
                .map(MediaHost.new)
                .where((host) => host.hasLabels)
                .map((host) => host.canonical)
                .toSet()
                .toList()
              ..sort())
          : (entries
                .map((jid) => jid.split('/').first.trim().toLowerCase())
                .where((jid) => jid.contains('@'))
                .toSet()
                .toList()
              ..sort());
    } else if (key == 'theme' && !['system', 'light', 'dark'].contains(value) ||
        key == 'timeline' && !['chat', 'social'].contains(value) ||
        key == 'serversView' && !['together', 'one'].contains(value)) {
      throw ArgumentError('Invalid preference value');
    } else if (!['theme', 'timeline', 'serversView'].contains(key) &&
        value is! bool &&
        !(key == 'stayConnected' && value == null)) {
      throw ArgumentError('A boolean preference is required');
    }
    final previous = _preferences[key];
    _preferences[key] = normalizedValue;
    try {
      await storage.write('preferences', jsonEncode(_preferences));
    } catch (_) {
      _preferences[key] = previous;
      rethrow;
    }
    _emitPreferences();
  }

  void _emitPreferences() => emit('preferences', {..._preferences});

  Future<T> _withPreConnectTransport<T>(
    Future<T> Function(RustTransport transport) fn,
  ) async {
    if (_transport != null) {
      return fn(_transport!);
    }
    final previous = _discoveryTransportLock ?? Future<void>.value();
    final completer = Completer<T>();
    final next = previous.catchError((Object _) {}).then((_) async {
      RustTransport? temp;
      try {
        temp = await transportFactory();
        completer.complete(await fn(temp));
      } catch (error, stack) {
        completer.completeError(error, stack);
      } finally {
        if (temp != null) {
          await temp.close().catchError((Object _) {});
        }
      }
    });
    _discoveryTransportLock = next;
    return completer.future;
  }

  Future<Map<String, dynamic>> _discoverServer(
    String rawInput, {
    bool apply = true,
  }) async {
    final input = rawInput.trim();
    if (input.isEmpty) {
      throw ArgumentError('Enter a server address or Waddle handle.');
    }
    return _withPreConnectTransport((transport) async {
      final start = runtimeMap(
        await transport.rpc('home_server_lookup_start', {'input': input}),
      );
      final jsonUrl = Uri.tryParse('${start['host_meta_json_url'] ?? ''}');
      final xrdUrl = Uri.tryParse('${start['host_meta_xrd_url'] ?? ''}');
      final ownsClient = _discoveryClient == null;
      final client = _discoveryClient;
      final results = await Future.wait<String?>([
        if (jsonUrl != null)
          fetchHostMetaDocument(jsonUrl, client: client)
        else
          Future<String?>.value(null),
        if (xrdUrl != null)
          fetchHostMetaDocument(xrdUrl, client: client)
        else
          Future<String?>.value(null),
      ]);
      if (ownsClient && client != null) {
        client.close();
      }
      final resolved = runtimeMap(
        await transport.rpc('home_server_lookup_resolve', {
          'input': input,
          if (results[0] != null) 'host_meta_json': results[0],
          if (results[1] != null) 'host_meta_xrd': results[1],
        }),
      );
      final origin = resolved['origin'];
      if (origin is String && apply && session['state'] == 'signedOut') {
        await _changeServer(origin);
      }
      return {
        ...resolved,
        if (start['domain'] != null) 'domain': start['domain'],
      };
    });
  }

  Future<dynamic> invoke(String method, Map<String, dynamic> args) async {
    if (_disposed || _closing) {
      throw StateError('This application runtime is closed.');
    }
    if (_accountTransition != null &&
        (method.startsWith('login.') ||
            method == 'session.logout' ||
            method == 'session.retry' ||
            method == 'session.discoverServer')) {
      return null;
    }
    switch (method) {
      case 'session.discoverServer':
        return _discoverServer(
          args['input'] as String,
          apply: args['apply'] != false,
        );
      case 'session.accounts':
        final saved = await _savedAccounts();
        if (session['state'] == 'signedOut') emit('accounts', {'saved': saved});
        return null;
      case 'session.park':
        return _changeAccount(() => _parkAccount());
      case 'session.resume':
        return _changeAccount(() => _resumeAccount(args));
      case 'ready':
        for (final entry in _snapshots.entries.toList()) {
          emit(entry.key, entry.value);
        }
        unawaited(start());
        return null;
      case 'login.server':
        return _changeServer(args['address'] as String);
      case 'login.providers':
        if (_serverChange != null) return null;
        unawaited(_loadProviders());
        return null;
      case 'login.select':
        if (_serverChange != null) return null;
        final id = args['id'];
        if (id is! String || id.isEmpty) {
          throw ArgumentError('Choose a provider.');
        }
        unawaited(_login(id));
        return null;
      case 'login.cancel':
        if (_serverChange != null) return null;
        _loginTicket++;
        emit('login', {
          'state': 'providers',
          'providers': _providers
              .map(
                (provider) => {
                  'id': provider['id'],
                  'name': provider['display_name'] ?? provider['id'],
                },
              )
              .toList(),
        });
        return null;
      case 'session.logout':
        await _signOut();
        return null;
      case 'session.retry':
        if (_credentials == null) {
          await restore();
        } else if (_connected) {
          await refreshHome();
        } else {
          _reconnect?.cancel();
          _reconnect = null;
          await _resumeConnection(generation, _connectionEpoch);
        }
        return null;
      case 'presence.active':
        _accountPresence.interaction();
        return null;
      case 'presence.select':
        return _accountPresence.select('${args['mode']}');
      case 'preferences.set':
        await _setPreference('${args['key']}', args['value']);
        return null;
      case 'navigation.consume':
        _snapshots.remove('navigate');
        return null;
      case 'link.open':
        return platform(method, args);
      default:
        if (jid == null || _credentials == null) {
          throw StateError('Sign in first.');
        }
        if (method.startsWith('admin.') &&
            (!_connected || (!_canManage && _administeredTenants.isEmpty))) {
          throw StateError('Community owner access is required.');
        }
        if (method == 'threads.list') {
          final page = runtimeMap(await surfaces.invoke(method, args));
          if (page['entries'] is! List) {
            throw StateError('Invalid thread listing.');
          }
          return {
            ...page,
            'entries': [
              for (final entry in runtimeRows(page['entries']))
                {
                  ...entry,
                  'group':
                      _inbox['${entry['channel']}\u0000${entry['thread_id']}']?['kind'] ==
                          'muc' ||
                      _channels.any(
                        (room) => room['room_jid'] == entry['channel'],
                      ),
                },
            ],
          };
        }
        if (method.startsWith('conversation.')) {
          return conversations.invoke(method, args);
        }
        if (method.startsWith('call.') ||
            method.startsWith('push.') ||
            method == 'file.pickFeedPicture' ||
            method == 'file.pickCameraBackground') {
          return platform(method, args);
        }
        return surfaces.invoke(method, args);
    }
  }

  void cacheSpaceImages(
    String service,
    String node, {
    String? avatarUrl,
    String? bannerUrl,
    bool clearAvatar = false,
    bool clearBanner = false,
  }) {
    final key = '$service|$node';
    final existing = Map<String, String?>.of(_spaceImages[key] ?? const {});
    if (clearAvatar) {
      existing['avatarUrl'] = null;
    } else if (avatarUrl != null) {
      existing['avatarUrl'] = avatarUrl;
    }
    if (clearBanner) {
      existing['bannerUrl'] = null;
    } else if (bannerUrl != null) {
      existing['bannerUrl'] = bannerUrl;
    }
    _spaceImages[key] = existing;
    _emitHome();
  }

  void _clearAccountProjections() {
    _accountPresence.clear();
    _deliveryResolved = false;
    _pushEnabled = false;
    _backgroundDemand = false;
    _callDemand = false;
    _disconnectNotified = true;
    _channels.clear();
    _spaces.clear();
    _spaceImages.clear();
    _spaceNames.clear();
    _followedSpaces.clear();
    _serverDisplayNames.clear();
    _unreachableServers.clear();
    _blockedJids.clear();
    _invitations.clear();
    _administeredTenants.clear();
    _activities.clear();
    _inbox.clear();
    _presence.clear();
    _notify.clear();
    _joined.clear();
    _joinRequests.clear();
    _settled = false;
    _canManage = false;
    _refreshFuture = null;
    _snapshots.removeWhere(
      (key, _) => !{'preferences', 'palette', 'login'}.contains(key),
    );
  }

  Future<void> _retire() async {
    _connectionEpoch++;
    _reconnect?.cancel();
    _reconnect = null;
    _connectTimeout?.cancel();
    _connectTimeout = null;
    _ping?.cancel();
    _connected = false;
    await _transportEvents?.cancel();
    _transportEvents = null;
    await _closeTransport();
    // A factory/connect already in flight can finish after the first close.
    // Retirement does not acknowledge ownership release until that handle has
    // also crossed its transport's disconnect fence.
    await _connecting;
    await _closeTransport();
  }

  Future<void> _closeTransport([RustTransport? created]) {
    final existing = _retirement;
    if (existing != null) {
      return existing;
    }
    final previous = created ?? _retiringTransport ?? _transport;
    if (previous == null) {
      return Future<void>.value();
    }
    if (identical(previous, _transport)) {
      _transport = null;
    }
    _retiringTransport = previous;
    late final Future<void> operation;
    operation = Future<void>.sync(previous.close).then(
      (_) {
        if (identical(_retiringTransport, previous)) {
          _retiringTransport = null;
          _retirement = null;
        }
      },
      onError: (Object error, StackTrace stack) {
        // The old handle remains the retirement barrier. A later explicit retry
        // may ask it to finish closing, but can never create a second socket first.
        if (identical(_retirement, operation)) {
          _retirement = null;
        }
        Error.throwWithStackTrace(error, stack);
      },
    );
    _retirement = operation;
    return operation;
  }

  Future<void> _signOut({bool revoke = true, bool park = false}) async {
    final credentials = _credentials;
    final owner = jid;
    final captured = generation;
    if (_callDemand) {
      try {
        await platform('call.hangup').timeout(const Duration(seconds: 2));
      } catch (_) {
        // Capture stops immediately; signaling is best effort before logout.
      }
      requireGeneration(this, captured);
    }
    final activeKey = _serverKey('session');
    final dataKey = _serverKey('account:$owner');
    final savedKey = owner == null ? null : _savedAccountKey(_server, owner);
    final snapshot = park ? jsonEncode(_persistent) : null;
    _generation++;
    _loginTicket++;
    _credentials = null;
    _persistent = {};
    _session = {
      'state': 'signedOut',
      if (authForServer != null) 'serverOrigin': _server.origin,
      if (storage is AccountKeyStorage) 'canSwitchAccounts': true,
    };
    _clearAccountProjections();
    conversations.onAccountChanged();
    surfaces.onAccountChanged();
    accountChangedObserver?.call();
    emit('session', _session);
    emit('connection', {'state': 'idle'});
    _emitPreferences();
    _emitHome();
    final operation = _lifecycleTail.catchError((Object _) {}).then((_) async {
      try {
        await _retire();
      } finally {
        await _storageTail.catchError((Object _) {});
        if (savedKey != null && storage is AccountKeyStorage) {
          await storage.write(
            savedKey,
            park ? credentials!['session_id'] as String : null,
          );
        }
        if (owner != null) await storage.write(dataKey, snapshot);
        await storage.write(activeKey, null);
      }
    });
    _lifecycleTail = operation;
    if (revoke && credentials?['session_id'] is String) {
      unawaited(
        auth
            .logout(credentials!['session_id'] as String)
            .catchError((Object _) {}),
      );
    }
    await operation;
  }

  Future<void> dispose() {
    final pending = _disposeFuture;
    if (pending != null) {
      return pending;
    }
    late final Future<void> operation;
    operation = _dispose().whenComplete(() {
      if (!_cleanupComplete && identical(_disposeFuture, operation)) {
        _disposeFuture = null;
      }
    });
    _disposeFuture = operation;
    return operation;
  }

  Future<void> _dispose() async {
    _accountPresence.disconnect();
    if (_cleanupComplete) {
      return;
    }
    _closing = true;
    _loginTicket++;
    _reconnect?.cancel();
    _ping?.cancel();
    _connectTimeout?.cancel();
    await _lifecycleTail.catchError((Object _) {});
    while (true) {
      final pending = _storageTail;
      await pending.catchError((Object _) {});
      if (identical(pending, _storageTail)) {
        break;
      }
    }
    if (!_disposed) {
      _disposed = true;
      _generation++;
      _loginTicket++;
    }
    await _retire();
    await _platformEvents?.cancel();
    conversations.dispose();
    surfaces.dispose();
    if (auth is ClosableAuthGateway) {
      (auth as ClosableAuthGateway).close();
    }
    await _events.close();
    _cleanupComplete = true;
  }

  static Duration _backoff(int attempt) => Duration(
    milliseconds:
        (min(60000, 1000 * pow(2, min(attempt, 6))) *
                (.8 + Random().nextDouble() * .4))
            .round(),
  );
}
