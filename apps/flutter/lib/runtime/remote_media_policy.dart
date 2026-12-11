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

  static const _serviceLabels = ['muc', 'spaces'];

  final String canonical;
  final bool hasLabels;

  /// The server a service host belongs to: `muc.` and `spaces.` labels are
  /// stripped so a room's service host maps to its server's domain.
  MediaHost get server {
    for (final label in _serviceLabels) {
      final prefix = '$label.';
      if (canonical.startsWith(prefix) && canonical.length > prefix.length) {
        return MediaHost(canonical.substring(prefix.length));
      }
    }
    return this;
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

/// Media loads by default. It is withheld only when the user turned it off
/// for the conversation's server or for the specific conversation (channel).
class RemoteMediaPolicy {
  RemoteMediaPolicy({
    Iterable<String> disabledServers = const [],
    Iterable<String> disabledConversations = const [],
  }) : _disabledServers = disabledServers
           .map((h) => MediaHost(h).canonical)
           .where((h) => h.isNotEmpty)
           .toSet(),
       _disabledConversations = disabledConversations
           .map((j) => j.trim().toLowerCase())
           .where((j) => j.isNotEmpty)
           .toSet();

  final Set<String> _disabledServers;
  final Set<String> _disabledConversations;

  RemoteMediaDecision decision({
    required String conversationJid,
    bool isLocalEcho = false,
    bool isEdited = false,
  }) {
    if (isLocalEcho && !isEdited) {
      return RemoteMediaDecision.allowed;
    }
    final bare = conversationJid.split('/').first.trim().toLowerCase();
    final server = MediaHost(_domainOf(bare)).server;
    if (_disabledConversations.contains(bare)) {
      return RemoteMediaDecision.withheld(server);
    }
    if (server.hasLabels && _disabledServers.contains(server.canonical)) {
      return RemoteMediaDecision.withheld(server);
    }
    return RemoteMediaDecision.allowed;
  }

  static String _domainOf(String jid) {
    final at = jid.indexOf('@');
    return at < 0 ? jid : jid.substring(at + 1);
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

/// Session-scoped consent per message (by presentation ID and optional MAM
/// archive ID) for media the user turned off for a server or channel.
class RemoteMediaConsent {
  final Set<(String, String, String)> _grants = <(String, String, String)>{};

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
    MediaURLDigest digest,
  ) {
    return _keys(conversationJid, message, digest).any(_grants.contains);
  }

  void clear() {
    _grants.clear();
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
