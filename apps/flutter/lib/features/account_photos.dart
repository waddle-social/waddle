part of '../app.dart';

class _PhotoScope extends InheritedWidget {
  const _PhotoScope({required this.bridge, required super.child});
  final WaddleBridge bridge;
  @override
  bool updateShouldNotify(_PhotoScope oldWidget) => oldWidget.bridge != bridge;
}

class _AccountAvatar extends StatelessWidget {
  const _AccountAvatar({
    required this.jid,
    required this.name,
    required this.size,
    this.online = false,
  });
  final String jid, name;
  final double size;
  final bool online;
  @override
  Widget build(BuildContext context) => PeerAvatar(
    bridge: context.dependOnInheritedWidgetOfExactType<_PhotoScope>()!.bridge,
    jid: jid,
    name: name,
    size: size,
    online: online,
  );
}
