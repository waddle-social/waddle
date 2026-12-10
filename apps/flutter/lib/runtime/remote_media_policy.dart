import 'dart:convert';
import 'dart:typed_data';

import 'package:crypto/crypto.dart' as crypto;

/// Canonical lowercase XMPP host domain without a trailing dot.
class MediaHost {
  MediaHost._(this.canonical, this.hasLabels);

  factory MediaHost(String domain) {
    var folded = domain.trim().toLowerCase();
    if (folded.endsWith('.')) {
      folded = folded.substring(0, folded.length - 1);
    }
    final hasLabels =
        folded.isNotEmpty &&
        !folded.split('.').any((segment) => segment.isEmpty);
    return MediaHost._(folded, hasLabels);
  }

  static const _homeServiceLabels = ['muc', 'spaces'];

  final String canonical;
  final bool hasLabels;

  /// A person is on the home server only when their domain matches the account host.
  bool isHomeAccountHost(MediaHost accountHost) =>
      hasLabels && accountHost.hasLabels && canonical == accountHost.canonical;

  /// A room is on the home server on the account host or its muc./spaces. subdomains.
  bool isHomeRoomHost(MediaHost accountHost) {
    if (!hasLabels || !accountHost.hasLabels) return false;
    if (canonical == accountHost.canonical) return true;
    return _homeServiceLabels.any(
      (label) => canonical == '$label.${accountHost.canonical}',
    );
  }

  @override
  bool operator ==(Object other) =>
      other is MediaHost && other.canonical == canonical;

  @override
  int get hashCode => canonical.hashCode;

  @override
  String toString() => canonical;
}

/// Decision for rendering media on a conversation message.
sealed class RemoteMediaDecision {
  const RemoteMediaDecision();

  static const allowed = AllowedRemoteMediaDecision();
  const factory RemoteMediaDecision.withheld([MediaHost? host]) =
      WithheldRemoteMediaDecision;

  bool get isAllowed => this is AllowedRemoteMediaDecision;
  MediaHost? get host => switch (this) {
    AllowedRemoteMediaDecision() => null,
    WithheldRemoteMediaDecision(:final host) => host,
  };
}

class AllowedRemoteMediaDecision extends RemoteMediaDecision {
  const AllowedRemoteMediaDecision();
}

class WithheldRemoteMediaDecision extends RemoteMediaDecision {
  const WithheldRemoteMediaDecision([this.host]);
  @override
  final MediaHost? host;
}

/// Evaluates whether inline remote media can load automatically based on
/// the conversation room and author JID provenance (not URL host).
class RemoteMediaPolicy {
  RemoteMediaPolicy(String accountJid)
    : _accountHost = MediaHost(_domainOf(accountJid));

  final MediaHost _accountHost;

  RemoteMediaDecision decision({
    required String conversationJid,
    required bool isRoom,
    bool isLocalEcho = false,
    bool isEdited = false,
    String? authorJid,
    String? correctionAuthorJid,
    bool matchesLocalRoomSend = false,
  }) {
    if (isLocalEcho && !isEdited) {
      return RemoteMediaDecision.allowed;
    }
    if (isRoom) {
      final foreignRoom = _foreignRoomHost(conversationJid);
      if (foreignRoom != null) {
        return matchesLocalRoomSend
            ? RemoteMediaDecision.allowed
            : RemoteMediaDecision.withheld(foreignRoom);
      }
    }
    final author = _nonEmpty(authorJid);
    final correctionAuthor = _nonEmpty(correctionAuthorJid);
    final foreignAuthor =
        (author == null ? null : _foreignHost(author)) ??
        (correctionAuthor == null ? null : _foreignHost(correctionAuthor));
    if (foreignAuthor != null) {
      return RemoteMediaDecision.withheld(foreignAuthor);
    }
    if (!isRoom && author == null) {
      return const RemoteMediaDecision.withheld(null);
    }
    return RemoteMediaDecision.allowed;
  }

  MediaHost? _foreignHost(String jid) {
    final domain = _domainOf(jid);
    if (domain.isEmpty) return null;
    final host = MediaHost(domain);
    return host.isHomeAccountHost(_accountHost) ? null : host;
  }

  MediaHost? _foreignRoomHost(String jid) {
    final domain = _domainOf(jid);
    if (domain.isEmpty) return null;
    final host = MediaHost(domain);
    return host.isHomeRoomHost(_accountHost) ? null : host;
  }

  static String? _nonEmpty(String? value) {
    if (value == null) return null;
    final trimmed = value.trim();
    return trimmed.isEmpty ? null : trimmed;
  }

  static String _domainOf(String jid) {
    final bare = jid.split('/').first.trim();
    final at = bare.indexOf('@');
    if (at < 0) return bare;
    return bare.substring(at + 1);
  }
}

/// SHA-256 digest of a message's rendered media URLs so consent is invalidated
/// if a message edit replaces media destinations.
class MediaURLDigest {
  MediaURLDigest._(this.hex);

  factory MediaURLDigest.fromMessage(
    Map<String, dynamic> message, {
    String? inlineImageUrl,
  }) {
    if (message['deleted'] == true || message['is_retracted'] == true) {
      return MediaURLDigest.fromUrls(files: const []);
    }
    final files = (message['files'] as List? ?? const [])
        .whereType<Map>()
        .map((e) => Map<String, dynamic>.from(e))
        .toList();
    final previews = (message['linkPreviews'] as List? ?? const [])
        .whereType<Map>()
        .map((e) => Map<String, dynamic>.from(e))
        .toList();
    return MediaURLDigest.fromUrls(
      inlineImageUrl: files.isEmpty ? inlineImageUrl : null,
      files: files,
      previews: previews,
    );
  }

  factory MediaURLDigest.fromUrls({
    String? inlineImageUrl,
    List<Map<String, dynamic>> files = const [],
    List<Map<String, dynamic>> previews = const [],
  }) {
    final builder = BytesBuilder(copy: false);
    void append(int tag, String? rawUrl) {
      if (rawUrl == null || rawUrl.trim().isEmpty) return;
      final urlBytes = utf8.encode(rawUrl.trim());
      builder.addByte(tag);
      final len = ByteData(8)..setUint64(0, urlBytes.length, Endian.big);
      builder.add(len.buffer.asUint8List());
      builder.add(urlBytes);
    }

    if (files.isEmpty && inlineImageUrl != null) {
      append(1, inlineImageUrl);
    }
    for (final file in files) {
      final url = '${file['url'] ?? file['downloadUrl'] ?? ''}';
      final mime = '${file['mimeType'] ?? file['media_type'] ?? ''}'
          .toLowerCase();
      final gated =
          mime.startsWith('image/') ||
          mime.startsWith('video/') ||
          mime.startsWith('audio/');
      append(gated ? 2 : 3, url);
    }
    for (final preview in previews) {
      append(
        4,
        preview['imageUrl'] as String? ?? preview['image_url'] as String?,
      );
      append(
        5,
        preview['videoUrl'] as String? ?? preview['video_url'] as String?,
      );
      append(
        6,
        preview['embedUrl'] as String? ?? preview['embed_url'] as String?,
      );
    }
    return MediaURLDigest._(
      crypto.sha256.convert(builder.takeBytes()).toString(),
    );
  }

  final String hex;

  @override
  bool operator ==(Object other) => other is MediaURLDigest && other.hex == hex;

  @override
  int get hashCode => hex.hashCode;

  @override
  String toString() => hex;
}

/// Session-scoped consent per message (by presentation ID and optional MAM archive ID)
/// combined with persistent per-host always-load permissions.
class RemoteMediaConsent {
  final Set<(String, String, String)> _grants = <(String, String, String)>{};
  final Set<String> _trustedHosts = <String>{};

  void setTrustedHosts(Iterable<String> hosts) {
    _trustedHosts
      ..clear()
      ..addAll(
        hosts.map((h) => MediaHost(h).canonical).where((h) => h.isNotEmpty),
      );
  }

  Set<String> get trustedHosts => Set.unmodifiable(_trustedHosts);

  void trustHost(String host) {
    final canonical = MediaHost(host).canonical;
    if (canonical.isNotEmpty) _trustedHosts.add(canonical);
  }

  void grantMessage(
    String conversationJid,
    Map<String, dynamic> message,
    MediaURLDigest digest,
  ) {
    for (final key in _keys(conversationJid, message, digest)) {
      _grants.add(key);
    }
  }

  bool isAllowed(
    String conversationJid,
    Map<String, dynamic> message,
    MediaURLDigest digest, {
    MediaHost? withheldHost,
  }) {
    if (withheldHost != null &&
        _trustedHosts.contains(withheldHost.canonical)) {
      return true;
    }
    return _keys(conversationJid, message, digest).any(_grants.contains);
  }

  void clear() {
    _grants.clear();
    _trustedHosts.clear();
  }

  List<(String, String, String)> _keys(
    String conversationJid,
    Map<String, dynamic> message,
    MediaURLDigest digest,
  ) {
    final id = '${message['presentationId'] ?? message['id'] ?? ''}';
    final archiveId = '${message['archiveId'] ?? message['archive_id'] ?? ''}';
    return [
      if (id.isNotEmpty) (conversationJid, 'row:$id', digest.hex),
      if (archiveId.isNotEmpty)
        (conversationJid, 'archive:$archiveId', digest.hex),
    ];
  }
}
