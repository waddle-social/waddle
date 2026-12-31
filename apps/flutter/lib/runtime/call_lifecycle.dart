typedef CallLifecycleRpcInvoker =
    Future<dynamic> Function(String method, [Map<String, dynamic> args]);

/// Records call setup/teardown metrics and emits `report_call_lifecycle` at most once per call.
class CallLifecycleTracker {
  CallLifecycleTracker(this._rpc, {DateTime Function()? now})
    : _now = now ?? DateTime.now;

  final CallLifecycleRpcInvoker _rpc;
  final DateTime Function() _now;

  String? _kind;
  String _setupOutcome = 'proposed';
  DateTime? _acceptedAt;
  int _reconnects = 0;
  bool _reported = false;

  bool get isTracking => _kind != null && !_reported;

  void start({required bool group, String setupOutcome = 'proposed'}) {
    _kind = group ? 'muc' : 'dm';
    _setupOutcome = setupOutcome;
    _acceptedAt = null;
    _reconnects = 0;
    _reported = false;
  }

  void markAccepted() {
    if (_kind == null || _reported) return;
    _setupOutcome = 'accepted';
    _acceptedAt ??= _now();
  }

  void recordReconnect() {
    if (_kind == null || _reported) return;
    _reconnects++;
  }

  String _durationBucket() {
    final accepted = _acceptedAt;
    if (accepted == null) return 'none';
    final seconds = _now().difference(accepted).inSeconds;
    if (seconds < 0) return 'none';
    if (seconds < 60) return 'under_one_minute';
    if (seconds < 600) return 'one_to_ten_minutes';
    if (seconds < 3600) return 'ten_to_sixty_minutes';
    return 'over_sixty_minutes';
  }

  String _reconnectBucket() {
    if (_reconnects <= 0) return 'none';
    if (_reconnects == 1) return 'once';
    return 'multiple';
  }

  Future<void> finish({required String endReason, String? setupOutcome}) async {
    if (_kind == null || _reported) {
      return;
    }
    _reported = true;
    final report = <String, dynamic>{
      'kind': _kind!,
      'setup_outcome': setupOutcome ?? _setupOutcome,
      'end_reason': endReason,
      'duration': _durationBucket(),
      'reconnects': _reconnectBucket(),
    };
    _kind = null;
    _acceptedAt = null;
    try {
      await _rpc('report_call_lifecycle', {'report': report});
    } catch (_) {
      /* Operational call telemetry is best-effort and must not disrupt teardown. */
    }
  }

  void reset() {
    _kind = null;
    _setupOutcome = 'proposed';
    _acceptedAt = null;
    _reconnects = 0;
    _reported = true;
  }
}
