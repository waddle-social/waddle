import 'context.dart';

typedef CallRpcInvoker =
    Future<dynamic> Function(String method, [Map<String, dynamic> args]);

/// Saves the user's existing XEP-0108 activity before publishing "In a call"
/// and restores or retracts it when the call ends.
class CallActivityManager {
  CallActivityManager(this._rpc);

  final CallRpcInvoker _rpc;

  bool _active = false;
  Map<String, dynamic>? _savedActivity;
  int _generation = 0;

  bool get isActive => _active;

  Future<void> enterCall() async {
    if (_active) {
      return;
    }
    final gen = ++_generation;
    Map<String, dynamic>? previous;
    try {
      final fetched = await _rpc('fetch_own_activity', const {});
      if (gen != _generation) return;
      final map = runtimeMap(fetched);
      final general = map['general']?.toString().trim() ?? '';
      final specific = map['specific']?.toString().trim() ?? '';
      final text = map['text']?.toString().trim() ?? '';
      if (general.isNotEmpty && text != 'In a call') {
        previous = {
          'general': general,
          if (specific.isNotEmpty) 'specific': specific,
          if (text.isNotEmpty) 'text': text,
          if (map['lang'] is String && (map['lang'] as String).isNotEmpty)
            'lang': map['lang'],
        };
      }
    } catch (_) {
      /* Older servers or stubs without XEP-0108 keep previous = null. */
    }
    if (gen != _generation) return;
    _savedActivity = previous;
    _active = true;
    try {
      await _rpc('publish_activity', const {
        'general': 'talking',
        'specific': 'on_the_phone',
        'text': 'In a call',
      });
    } catch (_) {
      /* Activity publication is best-effort and must never fail call setup. */
    }
  }

  Future<void> leaveCall() async {
    final gen = ++_generation;
    if (!_active) {
      return;
    }
    final saved = _savedActivity;
    _active = false;
    _savedActivity = null;
    if (gen != _generation) return;
    try {
      if (saved != null && saved.isNotEmpty) {
        await _rpc('publish_activity', saved);
      } else {
        await _rpc('retract_activity', const {});
      }
    } catch (_) {
      /* Restoring or retracting activity is best-effort. */
    }
  }

  void reset() {
    _generation++;
    _active = false;
    _savedActivity = null;
  }
}
