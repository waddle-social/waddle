import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';

import '../bridge.dart';
import '../design.dart';
import '../peer_photos.dart';
import '../runtime/context.dart' show bareJid;

class PeerAvatar extends StatelessWidget {
  const PeerAvatar({
    super.key,
    required this.bridge,
    required this.jid,
    required this.name,
    required this.size,
    this.online = false,
  });

  final WaddleBridge bridge;
  final String jid, name;
  final double size;
  final bool online;

  @override
  Widget build(BuildContext context) {
    Widget avatar(Uint8List? bytes) =>
        WaddleAvatar(name: name, size: size, online: online, bytes: bytes);
    final owner = bareJid(jid);
    if (!owner.contains('@')) return avatar(null);
    final profile = bridge.topic('profile');
    if (owner == bridge.session['jid'] && profile.containsKey('avatar')) {
      final own = profile['avatar'];
      return avatar(own is Uint8List ? own : null);
    }
    return ValueListenableBuilder(
      valueListenable: bridge.photos,
      builder: (_, photos, _) => _WatchedPhoto(
        key: ValueKey((photos, owner)),
        photos: photos,
        owner: owner,
        avatar: avatar,
      ),
    );
  }
}

class _WatchedPhoto extends StatefulWidget {
  const _WatchedPhoto({
    super.key,
    required this.photos,
    required this.owner,
    required this.avatar,
  });
  final PeerPhotos photos;
  final String owner;
  final Widget Function(Uint8List?) avatar;

  @override
  State<_WatchedPhoto> createState() => _WatchedPhotoState();
}

class _WatchedPhotoState extends State<_WatchedPhoto> {
  late final ValueListenable<Uint8List?> photo = widget.photos.watch(
    widget.owner,
  );
  @override
  void dispose() {
    widget.photos.release(widget.owner);
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => ValueListenableBuilder(
    valueListenable: photo,
    builder: (_, bytes, _) => widget.avatar(bytes),
  );
}
