import 'dart:async';

import 'package:flutter/foundation.dart';

/// One account's visible photos. Only successful reads survive the last view.
class PeerPhotos {
  PeerPhotos(this._fetch, {required bool connected}) : _connected = connected;

  final Future<Uint8List?> Function(String) _fetch;
  bool _connected;
  final _visible = <String, _Photo>{};
  final _recent = <String, Uint8List>{};
  int _bytes = 0;
  final _lanes = List.generate(4, (_) => Future<void>.value());
  int _next = 0;

  ValueListenable<Uint8List?> watch(String jid) {
    final photo = _visible.putIfAbsent(jid, () {
      final entry = _Photo(_take(jid));
      if (entry.value == null && _connected) _read(jid, entry);
      return entry;
    });
    photo.views++;
    return photo;
  }

  void release(String jid) {
    final photo = _visible[jid];
    if (photo == null || --photo.views > 0) return;
    _visible.remove(jid);
    final bytes = photo.fresh ? photo.value : null;
    photo.cancel();
    if (bytes != null) {
      _recent[jid] = bytes;
      _bytes += bytes.length;
      while (_recent.length > 96 || _bytes > 8 * 1024 * 1024) {
        _take(_recent.keys.first);
      }
    }
  }

  Uint8List? _take(String jid) {
    final bytes = _recent.remove(jid);
    _bytes -= bytes?.length ?? 0;
    return bytes;
  }

  void changed(String jid, {required bool removed}) {
    _take(jid);
    final photo = _visible[jid];
    if (photo == null) return;
    photo.cancel();
    if (removed) {
      photo.value = null;
    } else if (_connected) {
      _read(jid, photo);
    }
  }

  void setConnected(bool connected) {
    if (_connected == connected) return;
    _connected = connected;
    _recent.clear();
    _bytes = 0;
    for (final entry in _visible.entries) {
      entry.value.cancel();
      if (connected) _read(entry.key, entry.value);
    }
  }

  void dispose() {
    _connected = false;
    for (final photo in _visible.values) {
      photo.cancel();
      photo.value = null;
    }
    _visible.clear();
    _recent.clear();
    _bytes = 0;
  }

  void _read(String jid, _Photo photo, [int attempt = 0]) {
    final revision = photo.revision;
    final lane = _next++ % _lanes.length;
    _lanes[lane] = _lanes[lane].then((_) async {
      if (photo.revision != revision) return;
      try {
        final bytes = await _fetch(jid);
        if (photo.revision != revision) return;
        photo.fresh = true;
        photo.value = bytes;
      } catch (_) {
        // A null result means no readable photo. Only retry failed requests.
        if (photo.revision != revision || attempt >= 2) return;
        photo.retry = Timer(
          Duration(seconds: attempt == 0 ? 2 : 8),
          () => _read(jid, photo, attempt + 1),
        );
      }
    });
  }
}

class _Photo extends ValueNotifier<Uint8List?> {
  _Photo(super.value) : fresh = value != null;
  int views = 0;
  int revision = 0;
  bool fresh;
  Timer? retry;

  void cancel() {
    revision++;
    retry?.cancel();
    fresh = false;
  }
}
