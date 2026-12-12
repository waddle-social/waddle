import 'dart:async';

import 'package:flutter/foundation.dart' show VoidCallback;

import 'context.dart';

/// Resolves and caches display names for local and federated JIDs.
class DisplayNameResolver {
  DisplayNameResolver(this.context, {this.onUpdated, DateTime Function()? now})
    : _now = now ?? DateTime.now;

  final RuntimeContext context;
  final VoidCallback? onUpdated;
  final DateTime Function() _now;

  final Map<String, String> _names = {};
  final Map<String, Future<String?>> _pending = {};
  final Map<String, DateTime> _retryAt = {};
  int _generation = -1;

  static String? hostOf(String? rawJid) {
    if (rawJid == null || rawJid.isEmpty) return null;
    final bare = bareJid(rawJid);
    final at = bare.indexOf('@');
    if (at <= 0 || at + 1 >= bare.length) {
      return bare.contains('.') ? bare.toLowerCase() : null;
    }
    return bare.substring(at + 1).toLowerCase();
  }

  static bool isRemoteJid(String? targetJid, String? ownJid) {
    final targetHost = hostOf(targetJid);
    final ownHost = hostOf(ownJid);
    if (targetHost == null || ownHost == null) return false;
    return targetHost != ownHost;
  }

  void _syncGeneration() {
    if (_generation != context.generation) {
      reset();
      _generation = context.generation;
    }
  }

  void reset() {
    _names.clear();
    _pending.clear();
    _retryAt.clear();
  }

  String? peek(String? rawJid) {
    _syncGeneration();
    if (rawJid == null || rawJid.isEmpty) return null;
    return _names[bareJid(rawJid)];
  }

  void prime(String rawJid, String? name) {
    _syncGeneration();
    if (rawJid.isEmpty || name == null) return;
    final trimmed = name.trim();
    if (trimmed.isEmpty) return;
    _names.putIfAbsent(bareJid(rawJid), () => trimmed);
  }

  Future<String?> resolve(String rawJid, {String? roomJid}) async {
    _syncGeneration();
    if (rawJid.isEmpty) return null;
    final bare = bareJid(rawJid);
    if (!bare.contains('@')) return null;
    final cached = _names[bare];
    if (cached != null) return cached;
    final inflight = _pending[bare];
    if (inflight != null) return inflight;

    final captured = context.generation;
    final future = _resolveNow(bare, roomJid: roomJid, captured: captured);
    _pending[bare] = future;
    try {
      return await future;
    } finally {
      if (identical(_pending[bare], future)) {
        _pending.remove(bare);
      }
    }
  }

  Future<String?> _resolveNow(
    String bare, {
    String? roomJid,
    required int captured,
  }) async {
    try {
      final local = await context.rpc('display_name', {'jid': bare});
      if (context.generation != captured) return null;
      if (local is String && local.trim().isNotEmpty) {
        final trimmed = local.trim();
        final changed = _names[bare] != trimmed;
        _names[bare] = trimmed;
        if (changed) onUpdated?.call();
        return trimmed;
      }
    } catch (_) {
      // Fallback to remote resolution or localpart when unsupported.
    }

    if (!isRemoteJid(bare, context.jid)) {
      return null;
    }
    final retryAt = _retryAt[bare];
    if (retryAt != null && _now().isBefore(retryAt)) {
      return _names[bare];
    }

    try {
      final outcome = runtimeMap(
        await context.rpc('resolve_remote_name', {
          'jid': bare,
          if (roomJid != null && roomJid.trim().isNotEmpty)
            'room_jid': bareJid(roomJid),
        }),
      );
      if (context.generation != captured) return null;
      final retryMs = outcome['retry_after_ms'];
      if (retryMs is num && retryMs > 0) {
        _retryAt[bare] = _now().add(Duration(milliseconds: retryMs.round()));
      } else {
        _retryAt.remove(bare);
      }
      final name = outcome['name'];
      if (name is String && name.trim().isNotEmpty) {
        final trimmed = name.trim();
        final changed = _names[bare] != trimmed;
        _names[bare] = trimmed;
        if (changed) onUpdated?.call();
        return trimmed;
      }
    } catch (_) {
      // Remote lookup failure does not surface an error banner.
    }
    return _names[bare];
  }
}
