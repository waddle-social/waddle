// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:video_player/video_player.dart';

const int inlineDownloadWarningBytes = 20 * 1024 * 1024;

String formatAttachmentSize(int? bytes) {
  if (bytes == null || bytes <= 0) return '';
  if (bytes < 1024) return '$bytes B';
  if (bytes < 1024 * 1024) return '${(bytes / 1024).toStringAsFixed(1)} KB';
  return '${(bytes / (1024 * 1024)).toStringAsFixed(1)} MB';
}

class RemoteMediaGateCard extends StatelessWidget {
  const RemoteMediaGateCard({
    super.key,
    required this.host,
    required this.onAllowOnce,
    this.onAlwaysAllowHost,
  });

  final String? host;
  final VoidCallback onAllowOnce;
  final VoidCallback? onAlwaysAllowHost;

  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    final label = host != null && host!.isNotEmpty
        ? 'Media from $host'
        : 'Media from remote sender';
    return Padding(
      padding: const EdgeInsets.only(top: 8),
      child: Card.outlined(
        margin: EdgeInsets.zero,
        child: Padding(
          padding: const EdgeInsets.all(12),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            children: [
              Row(
                children: [
                  Icon(
                    Icons.privacy_tip_outlined,
                    size: 18,
                    color: colors.onSurfaceVariant,
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      label,
                      style: Theme.of(context).textTheme.titleSmall,
                    ),
                  ),
                ],
              ),
              const SizedBox(height: 6),
              Wrap(
                spacing: 8,
                runSpacing: 4,
                children: [
                  FilledButton.tonal(
                    onPressed: onAllowOnce,
                    child: const Text('Load media'),
                  ),
                  if (host != null && onAlwaysAllowHost != null)
                    TextButton(
                      onPressed: onAlwaysAllowHost,
                      child: Text('Always load from $host'),
                    ),
                ],
              ),
            ],
          ),
        ),
      ),
    );
  }
}

class InlineVideoCard extends StatefulWidget {
  const InlineVideoCard({
    super.key,
    required this.name,
    required this.url,
    required this.encrypted,
    required this.onOpenExternal,
    this.sizeBytes,
  });

  final String name;
  final String? url;
  final bool encrypted;
  final VoidCallback onOpenExternal;
  final int? sizeBytes;

  @override
  State<InlineVideoCard> createState() => _InlineVideoCardState();
}

class _InlineVideoCardState extends State<InlineVideoCard> {
  VideoPlayerController? _controller;
  bool _loading = false;
  bool _failed = false;

  @override
  void dispose() {
    _controller?.dispose();
    super.dispose();
  }

  Future<void> _startPlayback() async {
    final url = widget.url;
    if (widget.encrypted || url == null || url.isEmpty) {
      widget.onOpenExternal();
      return;
    }
    final uri = Uri.tryParse(url);
    if (uri == null ||
        uri.scheme != 'https' ||
        uri.host.isEmpty ||
        uri.userInfo.isNotEmpty) {
      widget.onOpenExternal();
      return;
    }
    setState(() {
      _loading = true;
      _failed = false;
    });
    VideoPlayerController? next;
    try {
      next = VideoPlayerController.networkUrl(uri);
      await next.initialize();
      await next.play();
      if (!mounted) {
        await next.dispose();
        return;
      }
      _controller?.dispose();
      setState(() {
        _controller = next;
        _loading = false;
      });
    } catch (_) {
      await next?.dispose();
      if (mounted) {
        setState(() {
          _loading = false;
          _failed = true;
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final controller = _controller;
    final size = formatAttachmentSize(widget.sizeBytes);
    if (controller != null && controller.value.isInitialized) {
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        mainAxisSize: MainAxisSize.min,
        children: [
          ClipRRect(
            borderRadius: BorderRadius.circular(12),
            child: AspectRatio(
              aspectRatio: controller.value.aspectRatio == 0
                  ? 16 / 9
                  : controller.value.aspectRatio,
              child: Stack(
                alignment: Alignment.bottomCenter,
                children: [
                  VideoPlayer(controller),
                  VideoProgressIndicator(controller, allowScrubbing: true),
                ],
              ),
            ),
          ),
          Row(
            children: [
              IconButton(
                tooltip: controller.value.isPlaying ? 'Pause' : 'Play',
                icon: Icon(
                  controller.value.isPlaying
                      ? Icons.pause_rounded
                      : Icons.play_arrow_rounded,
                ),
                onPressed: () {
                  if (controller.value.isPlaying) {
                    controller.pause();
                  } else {
                    controller.play();
                  }
                  setState(() {});
                },
              ),
              Expanded(
                child: Text(
                  widget.name,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                ),
              ),
              IconButton(
                tooltip: 'Open externally',
                icon: const Icon(Icons.open_in_new, size: 18),
                onPressed: widget.onOpenExternal,
              ),
            ],
          ),
        ],
      );
    }
    return ListTile(
      contentPadding: const EdgeInsets.symmetric(horizontal: 10),
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(12)),
      tileColor: Theme.of(context).colorScheme.surfaceContainerHighest,
      leading: Icon(
        widget.encrypted ? Icons.lock_outline : Icons.videocam_outlined,
      ),
      title: Text(widget.name, maxLines: 2, overflow: TextOverflow.ellipsis),
      subtitle: _failed
          ? const Text('Inline player unavailable · tap open to view')
          : (size.isEmpty ? null : Text('Video · $size')),
      trailing: _loading
          ? const SizedBox.square(
              dimension: 20,
              child: CircularProgressIndicator(strokeWidth: 2),
            )
          : Wrap(
              spacing: 4,
              children: [
                if (!widget.encrypted && !_failed && widget.url != null)
                  IconButton(
                    tooltip: 'Play video',
                    icon: const Icon(Icons.play_arrow_rounded),
                    onPressed: _startPlayback,
                  ),
                IconButton(
                  tooltip: 'Open externally',
                  icon: const Icon(Icons.open_in_new, size: 18),
                  onPressed: widget.onOpenExternal,
                ),
              ],
            ),
      onTap: widget.encrypted || _failed || widget.url == null
          ? widget.onOpenExternal
          : _startPlayback,
    );
  }
}

class InlineAudioCard extends StatefulWidget {
  const InlineAudioCard({
    super.key,
    required this.name,
    required this.url,
    required this.encrypted,
    required this.onOpenExternal,
    this.sizeBytes,
  });

  final String name;
  final String? url;
  final bool encrypted;
  final VoidCallback onOpenExternal;
  final int? sizeBytes;

  @override
  State<InlineAudioCard> createState() => _InlineAudioCardState();
}

class _InlineAudioCardState extends State<InlineAudioCard> {
  VideoPlayerController? _controller;
  bool _loading = false;
  bool _failed = false;

  @override
  void dispose() {
    _controller?.dispose();
    super.dispose();
  }

  Future<void> _toggle() async {
    final existing = _controller;
    if (existing != null && existing.value.isInitialized) {
      if (existing.value.isPlaying) {
        await existing.pause();
      } else {
        await existing.play();
      }
      if (mounted) setState(() {});
      return;
    }
    final url = widget.url;
    if (widget.encrypted || url == null || url.isEmpty) {
      widget.onOpenExternal();
      return;
    }
    final uri = Uri.tryParse(url);
    if (uri == null ||
        uri.scheme != 'https' ||
        uri.host.isEmpty ||
        uri.userInfo.isNotEmpty) {
      widget.onOpenExternal();
      return;
    }
    setState(() {
      _loading = true;
      _failed = false;
    });
    VideoPlayerController? next;
    try {
      next = VideoPlayerController.networkUrl(uri);
      await next.initialize();
      await next.play();
      if (!mounted) {
        await next.dispose();
        return;
      }
      _controller?.dispose();
      setState(() {
        _controller = next;
        _loading = false;
      });
    } catch (_) {
      await next?.dispose();
      if (mounted) {
        setState(() {
          _loading = false;
          _failed = true;
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final controller = _controller;
    final playing = controller?.value.isPlaying == true;
    final size = formatAttachmentSize(widget.sizeBytes);
    return ListTile(
      contentPadding: const EdgeInsets.symmetric(horizontal: 10),
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(12)),
      tileColor: Theme.of(context).colorScheme.surfaceContainerHighest,
      leading: _loading
          ? const SizedBox.square(
              dimension: 20,
              child: CircularProgressIndicator(strokeWidth: 2),
            )
          : IconButton(
              tooltip: playing ? 'Pause audio' : 'Play audio',
              icon: Icon(
                playing ? Icons.pause_rounded : Icons.play_arrow_rounded,
              ),
              onPressed: _failed ? widget.onOpenExternal : _toggle,
            ),
      title: Text(widget.name, maxLines: 2, overflow: TextOverflow.ellipsis),
      subtitle: _failed
          ? const Text('Audio player unavailable · open externally')
          : Text(size.isEmpty ? 'Audio clip' : 'Audio · $size'),
      trailing: IconButton(
        tooltip: 'Open externally',
        icon: const Icon(Icons.open_in_new, size: 18),
        onPressed: widget.onOpenExternal,
      ),
      onTap: _failed ? widget.onOpenExternal : _toggle,
    );
  }
}

class DocumentAttachmentCard extends StatelessWidget {
  const DocumentAttachmentCard({
    super.key,
    required this.name,
    required this.mimeType,
    required this.encrypted,
    required this.onOpen,
    this.sizeBytes,
  });

  final String name;
  final String mimeType;
  final bool encrypted;
  final VoidCallback onOpen;
  final int? sizeBytes;

  @override
  Widget build(BuildContext context) {
    final isPdf = mimeType.toLowerCase() == 'application/pdf';
    final size = formatAttachmentSize(sizeBytes);
    final tooLarge =
        sizeBytes != null && sizeBytes! > inlineDownloadWarningBytes;
    final meta = [
      if (isPdf) 'PDF document',
      if (size.isNotEmpty) size,
      if (tooLarge) 'Large download (>20 MB)',
    ].join(' · ');
    return ListTile(
      contentPadding: const EdgeInsets.symmetric(horizontal: 10),
      shape: RoundedRectangleBorder(borderRadius: BorderRadius.circular(12)),
      tileColor: Theme.of(context).colorScheme.surfaceContainerHighest,
      leading: Icon(
        encrypted
            ? Icons.lock_outline
            : isPdf
            ? Icons.picture_as_pdf_outlined
            : Icons.insert_drive_file_outlined,
      ),
      title: Text(name, maxLines: 2, overflow: TextOverflow.ellipsis),
      subtitle: meta.isEmpty ? null : Text(meta),
      trailing: const Icon(Icons.open_in_new, size: 18),
      onTap: () async {
        if (tooLarge) {
          final confirmed =
              await showDialog<bool>(
                context: context,
                builder: (dialog) => AlertDialog(
                  title: const Text('Download large file?'),
                  content: Text(
                    '$name is $size. Open and download this attachment?',
                  ),
                  actions: [
                    TextButton(
                      onPressed: () => Navigator.pop(dialog, false),
                      child: const Text('Cancel'),
                    ),
                    FilledButton(
                      onPressed: () => Navigator.pop(dialog, true),
                      child: const Text('Download'),
                    ),
                  ],
                ),
              ) ??
              false;
          if (!confirmed) return;
        }
        onOpen();
      },
    );
  }
}
