import 'dart:async';
import 'dart:convert';

import 'package:flutter/widgets.dart';

import 'context.dart';
import 'session_auth.dart';
import 'session_runtime.dart';
import 'storage.dart';

const int maxConnectedAccounts = 5;
const String _poolRegistryKey = 'pool:accounts';
const String _savedAccountPrefix = 'saved-account:';
const Set<String> _globalStorageKeys = {'preferences'};

/// Storage view isolated per account while sharing global app preferences.
class AccountScopedStorage implements AccountKeyStorage {
  AccountScopedStorage({required this.root, required this.accountId});

  final RuntimeStorage root;
  final String accountId;

  String get _scopePrefix => 'acct:${Uri.encodeComponent(accountId)}:';

  String _scoped(String key) =>
      _globalStorageKeys.contains(key) ? key : '$_scopePrefix$key';

  @override
  Future<String?> read(String key) => root.read(_scoped(key));

  @override
  Future<void> write(String key, String? value) =>
      root.write(_scoped(key), value);

  @override
  Future<List<String>> keysWithPrefix(String prefix) async {
    final store = root;
    if (store is! AccountKeyStorage) return const [];
    final raw = await store.keysWithPrefix('$_scopePrefix$prefix');
    return [
      for (final key in raw)
        if (key.startsWith(_scopePrefix)) key.substring(_scopePrefix.length),
    ];
  }
}

class AccountPoolSlot {
  AccountPoolSlot({
    required this.runtime,
    this.buildCallVideo,
    this.disposeExtra,
  });

  final SessionRuntime runtime;
  final Widget Function(BuildContext context, bool local)? buildCallVideo;
  final Future<void> Function()? disposeExtra;
}

typedef AccountPoolSlotFactory =
    Future<AccountPoolSlot> Function({
      required RuntimeStorage storage,
      required bool initiallyVisible,
      Uri? initialServer,
      void Function(Map<String, dynamic> rawEvent)? onRawEvent,
    });

class _ManagedSlot {
  _ManagedSlot({
    required this.id,
    required this.origin,
    required this.jid,
    this.username,
    required this.storage,
    required this.slot,
    required this.lastActiveMs,
    this.paused = false,
  });

  final String id;
  String origin;
  String jid;
  String? username;
  final RuntimeStorage storage;
  final AccountPoolSlot slot;
  int lastActiveMs;
  bool paused;
  StreamSubscription<Map<String, dynamic>>? subscription;

  SessionRuntime get runtime => slot.runtime;

  Map<String, dynamic> toRegistryJson() => {
    'id': id,
    'origin': origin,
    'jid': jid,
    if (username != null) 'username': username,
    'lastActiveMs': lastActiveMs,
  };
}

/// Coordinates up to [maxConnectedAccounts] concurrently connected XMPP accounts.
class AccountPool {
  AccountPool({
    required this.rootStorage,
    required this.createSlot,
    this.maxConnected = maxConnectedAccounts,
    bool initiallyVisible = true,
    this.onBackgroundMessage,
    DateTime Function()? now,
  }) : _visible = initiallyVisible,
       _now = now ?? DateTime.now;

  final RuntimeStorage rootStorage;
  final AccountPoolSlotFactory createSlot;
  final int maxConnected;
  final void Function(
    String accountId,
    String accountJid,
    String serverOrigin,
    Map<String, dynamic> event,
  )?
  onBackgroundMessage;
  final DateTime Function() _now;

  final Map<String, _ManagedSlot> _slots = {};
  final List<String> _order = [];
  final StreamController<Map<String, dynamic>> _events =
      StreamController<Map<String, dynamic>>.broadcast();
  final StreamController<void> _activeRuntimeChanges =
      StreamController<void>.broadcast(sync: true);

  _ManagedSlot? _staging;
  String? _activeId;
  bool _visible;
  bool _adding = false;
  bool _started = false;
  Future<void>? _startFuture;
  bool _disposed = false;
  int _generation = 1;
  Future<void> _serial = Future<void>.value();

  Stream<Map<String, dynamic>> get events => _events.stream;
  Stream<void> get activeRuntimeChanges => _activeRuntimeChanges.stream;
  int get generation => _generation;
  String? get activeId => _activeId;
  bool get adding => _adding;
  List<String> get accountIds => List.unmodifiable(_order);

  SessionRuntime? get activeRuntime {
    if (_adding || _activeId == null) return _staging?.runtime;
    return _slots[_activeId]?.runtime;
  }

  Widget buildCallVideo(BuildContext context, {bool local = false}) {
    final slot = (_adding || _activeId == null)
        ? _staging?.slot
        : _slots[_activeId]?.slot;
    return slot?.buildCallVideo?.call(context, local) ??
        const SizedBox.expand();
  }

  static String accountIdFor(String origin, String jid) =>
      '${HttpAuthGateway.serverOrigin(origin).origin}|${bareJid(jid)}';

  Future<T> _serialized<T>(Future<T> Function() action) {
    final completer = Completer<T>();
    final next = _serial.catchError((Object _) {}).then((_) async {
      try {
        completer.complete(await action());
      } catch (error, stack) {
        completer.completeError(error, stack);
      }
    });
    _serial = next;
    return completer.future;
  }

  Future<void> start() {
    if (_disposed) return Future<void>.value();
    _started = true;
    return _startFuture ??= _serialized(_startNow);
  }

  /// Any failure while opening the saved accounts must surface as a session
  /// error with a retry, never leave the shell on "Checking session." forever.
  Future<void> _startNow() async {
    try {
      await _startUnguarded();
    } catch (_) {
      _started = false;
      _startFuture = null;
      if (!_disposed) {
        _events.add({
          'topic': 'session',
          'data': {
            'state': 'error',
            'message': 'Could not open your saved accounts. Please try again.',
          },
          'generation': _generation,
        });
      }
    }
  }

  Future<void> _startUnguarded() async {
    if (_disposed) return;
    String? raw;
    try {
      raw = await rootStorage.read(_poolRegistryKey);
    } catch (_) {
      _started = false;
      _startFuture = null;
      if (!_disposed) {
        _events.add({
          'topic': 'session',
          'data': {
            'state': 'error',
            'message': 'Could not read the saved account. Please try again.',
          },
          'generation': _generation,
        });
      }
      return;
    }
    if (_disposed) return;

    Map<String, dynamic>? data;
    if (raw != null && raw.trim().isNotEmpty) {
      try {
        final decoded = jsonDecode(raw);
        if (decoded is Map) {
          data = runtimeMap(decoded);
        }
      } on FormatException {
        raw = null;
      }
    }

    if (data != null) {
      final savedActive = data['activeId'] as String?;
      for (final row in runtimeRows(data['accounts'])) {
        final id = row['id'];
        final origin = row['origin'];
        final jid = row['jid'];
        if (id is! String || origin is! String || jid is! String) continue;
        final scoped = AccountScopedStorage(root: rootStorage, accountId: id);
        final uri = HttpAuthGateway.serverOrigin(origin);
        final isTarget =
            (savedActive == null && _order.isEmpty) || savedActive == id;
        final shouldConnect = _order.length < maxConnected || isTarget;
        final slot = await createSlot(
          storage: scoped,
          initiallyVisible: _visible && isTarget,
          initialServer: uri,
          onRawEvent: (ev) => _handleBackgroundEvent(id, jid, origin, ev),
        );
        final managed = _ManagedSlot(
          id: id,
          origin: origin,
          jid: bareJid(jid),
          username: row['username'] as String?,
          storage: scoped,
          slot: slot,
          lastActiveMs:
              (row['lastActiveMs'] as num?)?.toInt() ??
              _now().millisecondsSinceEpoch,
          paused: !shouldConnect,
        );
        _attachManagedSlot(managed);
        _slots[id] = managed;
        _order.add(id);
      }
      _activeId = _slots.containsKey(savedActive)
          ? savedActive
          : (_order.isEmpty ? null : _order.first);
      await _reconcileConnections();
      for (final id in _order) {
        final slot = _slots[id]!;
        if (!slot.paused) {
          unawaited(slot.runtime.start());
        }
      }
      if (_order.isEmpty) {
        await _openStagingLogin();
      } else {
        _emitAccounts();
        _replayActiveSnapshots();
      }
      return;
    }

    // Legacy single-account or fresh startup path using rootStorage.
    await _openStagingLogin(storageOverride: rootStorage);
  }

  void _attachManagedSlot(_ManagedSlot managed) {
    managed.subscription = managed.runtime.events.listen((event) {
      if (_disposed) return;
      final topic = event['topic'];
      if (topic == 'session') {
        final data = runtimeMap(event['data']);
        if (data['username'] is String) {
          managed.username = data['username'] as String;
        }
      }
      if (!_adding && managed.id == _activeId) {
        _forwardFromActive(event);
      }
      if (topic == 'home' || topic == 'connection' || topic == 'call') {
        _emitAccounts();
      }
    });
  }

  Future<void> _openStagingLogin({
    RuntimeStorage? storageOverride,
    Uri? initialServer,
  }) async {
    await _disposeStaging();
    final stagingStorage = storageOverride ?? InMemoryPoolStorage(rootStorage);
    final slot = await createSlot(
      storage: stagingStorage,
      initiallyVisible: _visible,
      initialServer: initialServer,
    );
    final managed = _ManagedSlot(
      id: '__staging__',
      origin: (initialServer ?? HttpAuthGateway.defaultBaseUri).origin,
      jid: '',
      storage: stagingStorage,
      slot: slot,
      lastActiveMs: _now().millisecondsSinceEpoch,
    );
    _staging = managed;
    managed.subscription = managed.runtime.events.listen((event) {
      if (_disposed || !identical(_staging, managed)) return;
      final topic = event['topic'];
      final data = runtimeMap(event['data']);
      if (topic == 'session' && data['state'] == 'ready') {
        final readyJid = data['jid'];
        final origin =
            (data['serverOrigin'] as String?) ?? managed.runtime.serverOrigin;
        if (readyJid is String && readyJid.contains('@')) {
          unawaited(_promoteStagingSlot(managed, origin, readyJid, data));
          return;
        }
      }
      if (_adding || _activeId == null) {
        _forwardFromActive(event);
      }
    });
    _activeRuntimeChanges.add(null);
    unawaited(managed.runtime.start());
    _emitAccounts();
  }

  Future<void> _promoteStagingSlot(
    _ManagedSlot staging,
    String origin,
    String rawJid,
    Map<String, dynamic> sessionData,
  ) => _serialized(() async {
    if (_disposed || !identical(_staging, staging)) return;
    final bare = bareJid(rawJid);
    final normalizedOrigin = HttpAuthGateway.serverOrigin(origin).origin;
    final id = accountIdFor(normalizedOrigin, bare);

    // Copy credentials + persistent account keys into the scoped storage for [id].
    final scoped = AccountScopedStorage(root: rootStorage, accountId: id);
    await _copyStagingStorage(staging.storage, scoped, normalizedOrigin, bare);

    // Also migrate any legacy `saved-account:` tokens once.
    if (identical(staging.storage, rootStorage)) {
      await _migrateSavedAccountsFromRoot();
    }

    await _disposeSlot(staging);
    _staging = null;

    if (_slots.containsKey(id)) {
      final old = _slots.remove(id)!;
      _order.remove(id);
      await old.subscription?.cancel();
      await old.runtime.dispose();
      await old.slot.disposeExtra?.call();
    }

    final slot = await createSlot(
      storage: scoped,
      initiallyVisible: _visible,
      initialServer: HttpAuthGateway.serverOrigin(normalizedOrigin),
      onRawEvent: (ev) =>
          _handleBackgroundEvent(id, bare, normalizedOrigin, ev),
    );
    final managed = _ManagedSlot(
      id: id,
      origin: normalizedOrigin,
      jid: bare,
      username: sessionData['username'] as String?,
      storage: scoped,
      slot: slot,
      lastActiveMs: _now().millisecondsSinceEpoch,
      paused: false,
    );
    _attachManagedSlot(managed);
    _slots[id] = managed;
    _order.remove(id);
    _order.insert(0, id);
    _adding = false;
    _activeId = id;
    _generation++;
    await _reconcileConnections();
    await _persistRegistry();
    _activeRuntimeChanges.add(null);
    unawaited(managed.runtime.start());
    _emitAccounts();
    _replayActiveSnapshots();
  });

  Future<void> _copyStagingStorage(
    RuntimeStorage from,
    AccountScopedStorage to,
    String origin,
    String bare,
  ) async {
    final uri = HttpAuthGateway.serverOrigin(origin);
    final serverKeyPrefix = uri == HttpAuthGateway.defaultBaseUri
        ? ''
        : 'server:${uri.origin}:';
    final preferredSessionKey = '${serverKeyPrefix}session';
    String? sourceSessionKey;
    var sessionVal = await from.read(preferredSessionKey);
    if (sessionVal != null) {
      sourceSessionKey = preferredSessionKey;
    } else if (serverKeyPrefix.isNotEmpty) {
      sessionVal = await from.read('session');
      if (sessionVal != null) {
        sourceSessionKey = 'session';
      }
    }
    if (sessionVal != null) {
      await to.write(preferredSessionKey, sessionVal);
      if (identical(from, rootStorage) && sourceSessionKey != null) {
        await from.write(sourceSessionKey, null);
      }
    }
    await to.write('serverOrigin', uri.toString());
    final acctKey = '${serverKeyPrefix}account:$bare';
    final acctVal =
        await from.read(acctKey) ?? await from.read('account:$bare');
    if (acctVal != null) {
      await to.write(acctKey, acctVal);
    }
    final resVal = await from.read('resource');
    if (resVal != null) {
      await to.write('resource', resVal);
    }
  }

  Future<void> _migrateSavedAccountsFromRoot() async {
    final store = rootStorage;
    if (store is! AccountKeyStorage) return;
    final keys = await store.keysWithPrefix(_savedAccountPrefix);
    for (final key in keys) {
      final parts = key.substring(_savedAccountPrefix.length).split('/');
      if (parts.length != 2) continue;
      final savedOrigin = Uri.decodeComponent(parts[0]);
      final savedJid = bareJid(Uri.decodeComponent(parts[1]));
      final token = await store.read(key);
      if (token == null || token.isEmpty) continue;
      final id = accountIdFor(savedOrigin, savedJid);
      if (_slots.containsKey(id)) {
        await store.write(key, null);
        continue;
      }
      final uri = HttpAuthGateway.serverOrigin(savedOrigin);
      final serverPrefix = uri == HttpAuthGateway.defaultBaseUri
          ? ''
          : 'server:${uri.origin}:';
      final scoped = AccountScopedStorage(root: rootStorage, accountId: id);
      await scoped.write('serverOrigin', uri.toString());
      await scoped.write('${serverPrefix}session', token);
      final slot = await createSlot(
        storage: scoped,
        initiallyVisible: false,
        initialServer: uri,
        onRawEvent: (ev) =>
            _handleBackgroundEvent(id, savedJid, uri.origin, ev),
      );
      final managed = _ManagedSlot(
        id: id,
        origin: uri.origin,
        jid: savedJid,
        storage: scoped,
        slot: slot,
        lastActiveMs: _now().millisecondsSinceEpoch - 1,
        paused: _order.length >= maxConnected,
      );
      _attachManagedSlot(managed);
      _slots[id] = managed;
      _order.add(id);
      if (!managed.paused) {
        unawaited(managed.runtime.start());
      }
      await store.write(key, null);
    }
  }

  Future<void> _disposeStaging() async {
    final staging = _staging;
    if (staging == null) return;
    _staging = null;
    await _disposeSlot(staging);
  }

  Future<void> _disposeSlot(_ManagedSlot managed) async {
    await managed.subscription?.cancel();
    await managed.runtime.dispose();
    await managed.slot.disposeExtra?.call();
  }

  Future<void> _persistRegistry() async {
    final payload = {
      'activeId': _activeId,
      'accounts': [
        for (final id in _order)
          if (_slots[id] case final slot?) slot.toRegistryJson(),
      ],
    };
    await rootStorage.write(_poolRegistryKey, jsonEncode(payload));
  }

  Future<void> _reconcileConnections() async {
    final keep = <String>{};
    if (!_adding && _activeId != null && _slots.containsKey(_activeId)) {
      keep.add(_activeId!);
    }
    for (final id in _order) {
      final slot = _slots[id];
      if (slot != null && slot.runtime.hasActiveCall) {
        keep.add(id);
      }
    }
    if (keep.length < maxConnected) {
      final byMru = [
        for (final id in _order)
          if (!keep.contains(id) && _slots.containsKey(id)) _slots[id]!,
      ]..sort((a, b) => b.lastActiveMs.compareTo(a.lastActiveMs));
      for (final slot in byMru) {
        if (keep.length >= maxConnected) break;
        keep.add(slot.id);
      }
    }

    for (final id in _order) {
      final slot = _slots[id];
      if (slot == null) continue;
      final isActive = !_adding && id == _activeId;
      if (keep.contains(id)) {
        if (slot.paused) {
          slot.paused = false;
          await slot.runtime.resumeConnection(keepAlive: !isActive);
          unawaited(slot.runtime.start());
        } else {
          slot.runtime.setPoolKeepAlive(!isActive);
        }
        await slot.runtime.onVisibility(_visible && isActive);
      } else {
        if (!slot.paused) {
          slot.paused = true;
          await slot.runtime.suspendConnection();
        }
      }
    }
  }

  void _handleBackgroundEvent(
    String accountId,
    String accountJid,
    String origin,
    Map<String, dynamic> event,
  ) {
    if (_disposed) return;
    if (!_adding && accountId == _activeId) return;
    if (event['type'] == 'message') {
      onBackgroundMessage?.call(accountId, accountJid, origin, event);
    }
  }

  void _forwardFromActive(Map<String, dynamic> event) {
    if (_disposed) return;
    _events.add({
      'topic': event['topic'],
      'data': event['data'],
      'generation': _generation,
    });
  }

  void _replayActiveSnapshots() {
    if (_disposed) return;
    final rt = activeRuntime;
    if (rt == null) return;
    for (final entry in rt.snapshots.entries) {
      _events.add({
        'topic': entry.key,
        'data': entry.value,
        'generation': _generation,
      });
    }
  }

  Map<String, dynamic> _accountsPayload() {
    final items = <Map<String, dynamic>>[];
    final saved = <Map<String, dynamic>>[];
    var inactiveUnread = 0;
    Map<String, dynamic>? otherCall;

    for (final id in _order) {
      final slot = _slots[id];
      if (slot == null) continue;
      final isActive = !_adding && id == _activeId;
      final unread = slot.runtime.totalUnread;
      final call = slot.runtime.hasActiveCall;
      if (!isActive) {
        inactiveUnread += unread;
        if (call && otherCall == null) {
          otherCall = {
            'id': id,
            'jid': slot.jid,
            'origin': slot.origin,
            'state': slot.runtime.activeCallState,
          };
        }
      }
      final entry = {
        'id': id,
        'jid': slot.jid,
        'origin': slot.origin,
        'name':
            slot.username ??
            slot.runtime.session['username'] ??
            slot.jid.split('@').first,
        'active': isActive,
        'paused': slot.paused,
        'connected': slot.runtime.connectionState == 'ready',
        'connectionState': slot.paused
            ? 'paused'
            : slot.runtime.connectionState,
        'unread': unread,
        'hasCall': call,
      };
      items.add(entry);
      if (!isActive) {
        saved.add(entry);
      }
    }
    return {
      'activeId': _adding ? null : _activeId,
      'adding': _adding,
      'accounts': items,
      'saved': saved,
      'inactiveUnread': inactiveUnread,
      'otherAccountCall': otherCall,
    };
  }

  void _emitAccounts() {
    if (_disposed) return;
    _events.add({
      'topic': 'accounts',
      'data': _accountsPayload(),
      'generation': _generation,
    });
  }

  Future<void> switchAccount(String targetIdOrJid) => _serialized(() async {
    if (_disposed) return;
    final matched = _slots.containsKey(targetIdOrJid)
        ? targetIdOrJid
        : _order.firstWhere(
            (id) => _slots[id]?.jid == bareJid(targetIdOrJid),
            orElse: () => '',
          );
    if (matched.isEmpty || !_slots.containsKey(matched)) {
      throw StateError('This account could not be found.');
    }
    if (!_adding && _activeId == matched) return;
    _adding = false;
    await _disposeStaging();
    _activeId = matched;
    _slots[matched]!.lastActiveMs = _now().millisecondsSinceEpoch;
    _generation++;
    await _reconcileConnections();
    await _persistRegistry();
    _activeRuntimeChanges.add(null);
    _emitAccounts();
    _replayActiveSnapshots();
  });

  Future<void> onVisibility(bool visible) {
    _visible = visible;
    return _serialized(() async {
      if (_adding) {
        await _staging?.runtime.onVisibility(visible);
      }
      await _reconcileConnections();
    });
  }

  Future<dynamic> invoke(
    String method, [
    Map<String, dynamic> args = const {},
  ]) async {
    if (_disposed) throw StateError('The application runtime is closed.');
    switch (method) {
      case 'session.accounts':
        _emitAccounts();
        return _accountsPayload();
      case 'account.switch':
        final id = args['id'] as String?;
        final target =
            id ??
            (args['origin'] is String && args['jid'] is String
                ? accountIdFor(args['origin'] as String, args['jid'] as String)
                : args['jid'] as String? ?? '');
        await switchAccount(target);
        return null;
      case 'session.resume':
        if (args['origin'] is String && args['jid'] is String) {
          final id = accountIdFor(
            args['origin'] as String,
            args['jid'] as String,
          );
          if (_slots.containsKey(id)) {
            await switchAccount(id);
            return null;
          }
        }
        return _staging?.runtime.invoke(method, args);
      case 'account.add':
      case 'session.park':
        return _serialized(() async {
          _adding = true;
          _generation++;
          final uri = args['server'] is String
              ? HttpAuthGateway.serverOrigin(args['server'] as String)
              : null;
          await _openStagingLogin(initialServer: uri);
        });
      case 'account.cancelAdd':
        return _serialized(() async {
          if (!_adding) return;
          _adding = false;
          await _disposeStaging();
          _generation++;
          await _reconcileConnections();
          _activeRuntimeChanges.add(null);
          _emitAccounts();
          _replayActiveSnapshots();
        });
      case 'account.remove':
        final target =
            args['id'] as String? ??
            (args['origin'] is String && args['jid'] is String
                ? accountIdFor(args['origin'] as String, args['jid'] as String)
                : _activeId);
        if (target == null || !_slots.containsKey(target)) return null;
        return _removeSlot(target);
      case 'session.logout':
        if (activeRuntime == null) {
          return _serialized(() async {
            _started = true;
            try {
              await rootStorage.write(_poolRegistryKey, null);
            } catch (_) {}
            _adding = false;
            await _openStagingLogin(storageOverride: rootStorage);
          });
        }
        if (_adding || _activeId == null) {
          return _staging?.runtime.invoke(method, args);
        }
        return _removeSlot(_activeId!);
      case 'session.retry':
        if (activeRuntime == null) {
          await start();
          return null;
        }
        return _forwardInvoke(method, args);
      case 'ready':
        if (!_started) {
          await start();
        } else if (_startFuture != null) {
          await _startFuture;
        }
        _emitAccounts();
        _replayActiveSnapshots();
        final rt = activeRuntime;
        if (rt != null) {
          unawaited(rt.start());
        }
        return null;
      case 'call.start':
      case 'call.propose':
      case 'call.accept':
        for (final entry in _slots.entries) {
          if (entry.key != _activeId && entry.value.runtime.hasActiveCall) {
            throw StateError(
              'End the active call on ${entry.value.jid} before starting a call here.',
            );
          }
        }
        return _forwardInvoke(method, args);
      default:
        return _forwardInvoke(method, args);
    }
  }

  Future<void> _removeSlot(String id) => _serialized(() async {
    final slot = _slots.remove(id);
    if (slot == null) return;
    _order.remove(id);
    try {
      await slot.runtime.invoke('session.logout', const {});
    } catch (_) {
      // Best-effort revoke before clearing local scoped credentials.
    }
    await _disposeSlot(slot);
    final root = rootStorage;
    if (root is AccountKeyStorage) {
      final prefix = 'acct:${Uri.encodeComponent(id)}:';
      for (final key in await root.keysWithPrefix(prefix)) {
        await root.write(key, null);
      }
    }
    if (_activeId == id) {
      _activeId = _order.isEmpty ? null : _order.first;
    }
    _generation++;
    await _persistRegistry();
    await _reconcileConnections();
    if (_order.isEmpty) {
      _adding = false;
      await _openStagingLogin(storageOverride: rootStorage);
    } else {
      _activeRuntimeChanges.add(null);
      _emitAccounts();
      _replayActiveSnapshots();
    }
  });

  Future<dynamic> _forwardInvoke(String method, Map<String, dynamic> args) {
    final rt = activeRuntime;
    if (rt == null) {
      throw StateError('No active account is available.');
    }
    return rt.invoke(method, args);
  }

  Future<void> dispose() async {
    if (_disposed) return;
    _disposed = true;
    await _disposeStaging();
    for (final slot in _slots.values.toList()) {
      await _disposeSlot(slot);
    }
    _slots.clear();
    _order.clear();
    await _activeRuntimeChanges.close();
    await _events.close();
  }
}

/// Ephemeral storage wrapper for add-account staging until credentials promote.
class InMemoryPoolStorage implements RuntimeStorage {
  InMemoryPoolStorage(this.backingForPrefs);

  final RuntimeStorage backingForPrefs;
  final Map<String, String> _values = {};

  @override
  Future<String?> read(String key) async {
    if (_globalStorageKeys.contains(key)) return backingForPrefs.read(key);
    return _values[key];
  }

  @override
  Future<void> write(String key, String? value) async {
    if (_globalStorageKeys.contains(key)) {
      return backingForPrefs.write(key, value);
    }
    if (value == null) {
      _values.remove(key);
    } else {
      _values[key] = value;
    }
  }
}
