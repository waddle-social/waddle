// ignore: deprecated_member_use
import 'package:flutter/material.dart';

import '../app.dart' show perform, records;
import '../bridge.dart';
import '../design.dart';

/// Owner dialog to publish or retract Space avatar/banner images and room links.
Future<void> showSpaceImageEditor(
  BuildContext context, {
  required WaddleBridge bridge,
  required Map<String, dynamic> space,
}) => showDialog<void>(
  context: context,
  builder: (_) => _SpaceImageEditorDialog(bridge: bridge, space: space),
);

class _SpaceImageEditorDialog extends StatefulWidget {
  const _SpaceImageEditorDialog({required this.bridge, required this.space});

  final WaddleBridge bridge;
  final Map<String, dynamic> space;

  @override
  State<_SpaceImageEditorDialog> createState() =>
      _SpaceImageEditorDialogState();
}

class _SpaceImageEditorDialogState extends State<_SpaceImageEditorDialog> {
  final _avatarUrl = TextEditingController();
  final _bannerUrl = TextEditingController();
  bool _busy = false;

  String get _service => '${widget.space['serviceJid'] ?? ''}';
  String get _node => '${widget.space['id'] ?? ''}';

  @override
  void initState() {
    super.initState();
    _avatarUrl.text = '${widget.space['avatarUrl'] ?? ''}';
    _bannerUrl.text = '${widget.space['bannerUrl'] ?? ''}';
  }

  @override
  void dispose() {
    _avatarUrl.dispose();
    _bannerUrl.dispose();
    super.dispose();
  }

  Future<void> _pickAndPublish(String kind) async {
    setState(() => _busy = true);
    try {
      await perform(context, () async {
        final uploaded = await widget.bridge.invoke('file.pickFeedPicture');
        if (uploaded is Map && uploaded['url'] is String) {
          final url = uploaded['url'] as String;
          if (kind == 'avatar') {
            _avatarUrl.text = url;
          } else {
            _bannerUrl.text = url;
          }
          await widget.bridge.invoke('space.publishImage', {
            'service': _service,
            'node': _node,
            'kind': kind,
            'image': {
              'url': url,
              'content_type': uploaded['media_type'] ?? 'image/png',
              'bytes': (uploaded['size'] as num?)?.toInt() ?? 0,
              'id':
                  uploaded['id'] ??
                  '$kind-${DateTime.now().millisecondsSinceEpoch}',
            },
          });
        }
      });
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _publishUrl(String kind, String url) async {
    final trimmed = url.trim();
    if (trimmed.isEmpty) return;
    setState(() => _busy = true);
    try {
      await perform(
        context,
        () => widget.bridge.invoke('space.publishImage', {
          'service': _service,
          'node': _node,
          'kind': kind,
          'image': {
            'url': trimmed,
            'content_type': 'image/png',
            'bytes': 0,
            'id': '$kind-${trimmed.hashCode}',
          },
        }),
      );
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _removeImage(String kind) async {
    setState(() => _busy = true);
    try {
      await perform(
        context,
        () => widget.bridge.invoke('space.retractImage', {
          'service': _service,
          'node': _node,
          'kind': kind,
        }),
      );
      if (kind == 'avatar') {
        _avatarUrl.clear();
      } else {
        _bannerUrl.clear();
      }
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final name = '${widget.space['name'] ?? _node}';
    return AnimatedBuilder(
      animation: widget.bridge,
      builder: (context, _) {
        final allRooms = records(
          widget.bridge.home['rooms'],
        ).where((r) => r['groupDm'] != true).toList();
        return AlertDialog(
          title: Text('Customize $name'),
          content: SizedBox(
            width: 420,
            child: SingleChildScrollView(
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  Row(
                    children: [
                      WaddleAvatar(name: name, size: 40),
                      const SizedBox(width: 12),
                      Expanded(
                        child: TextField(
                          controller: _avatarUrl,
                          enabled: !_busy,
                          decoration: const InputDecoration(
                            labelText: 'Space avatar URL',
                          ),
                        ),
                      ),
                    ],
                  ),
                  const SizedBox(height: 8),
                  Wrap(
                    spacing: 8,
                    children: [
                      OutlinedButton.icon(
                        onPressed: _busy
                            ? null
                            : () => _pickAndPublish('avatar'),
                        icon: const Icon(Icons.upload_outlined, size: 18),
                        label: const Text('Upload avatar'),
                      ),
                      FilledButton.tonal(
                        onPressed: _busy
                            ? null
                            : () => _publishUrl('avatar', _avatarUrl.text),
                        child: const Text('Save avatar'),
                      ),
                      TextButton(
                        onPressed: _busy ? null : () => _removeImage('avatar'),
                        child: const Text('Remove'),
                      ),
                    ],
                  ),
                  const SizedBox(height: 16),
                  TextField(
                    controller: _bannerUrl,
                    enabled: !_busy,
                    decoration: const InputDecoration(
                      labelText: 'Space banner URL',
                    ),
                  ),
                  const SizedBox(height: 8),
                  Wrap(
                    spacing: 8,
                    children: [
                      OutlinedButton.icon(
                        onPressed: _busy
                            ? null
                            : () => _pickAndPublish('banner'),
                        icon: const Icon(Icons.image_outlined, size: 18),
                        label: const Text('Upload banner'),
                      ),
                      FilledButton.tonal(
                        onPressed: _busy
                            ? null
                            : () => _publishUrl('banner', _bannerUrl.text),
                        child: const Text('Save banner'),
                      ),
                      TextButton(
                        onPressed: _busy ? null : () => _removeImage('banner'),
                        child: const Text('Remove'),
                      ),
                    ],
                  ),
                  if (allRooms.isNotEmpty) ...[
                    const SizedBox(height: 16),
                    Text(
                      'Linked rooms',
                      style: Theme.of(context).textTheme.titleSmall,
                    ),
                    const SizedBox(height: 6),
                    for (final room in allRooms)
                      SwitchListTile(
                        dense: true,
                        contentPadding: EdgeInsets.zero,
                        title: Text('${room['name'] ?? room['jid']}'),
                        value: room['spaceId'] == _node,
                        onChanged: _busy
                            ? null
                            : (linked) async {
                                setState(() => _busy = true);
                                try {
                                  await perform(
                                    context,
                                    () => widget.bridge.invoke(
                                      linked
                                          ? 'space.linkRoom'
                                          : 'space.unlinkRoom',
                                      {
                                        'spacesServiceJid': _service,
                                        'spaceNode': _node,
                                        'roomJid': room['jid'],
                                        if (linked)
                                          'name':
                                              '${room['name'] ?? room['jid']}',
                                      },
                                    ),
                                  );
                                } finally {
                                  if (mounted) setState(() => _busy = false);
                                }
                              },
                      ),
                  ],
                ],
              ),
            ),
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context),
              child: const Text('Done'),
            ),
          ],
        );
      },
    );
  }
}
