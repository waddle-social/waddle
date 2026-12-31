// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'verified_image.dart';

class MediaGalleryItem {
  const MediaGalleryItem({
    required this.name,
    required this.cacheKey,
    required this.fetch,
    this.onOpen,
  });

  final String name;
  final String cacheKey;
  final Future<Uint8List> Function() fetch;
  final VoidCallback? onOpen;
}

Future<void> showMediaGallery(
  BuildContext context, {
  required List<MediaGalleryItem> items,
  int initialIndex = 0,
  VerifiedImageCache? cache,
}) {
  if (items.isEmpty) return Future.value();
  return showDialog<void>(
    context: context,
    useSafeArea: false,
    builder: (_) => _MediaGalleryDialog(
      items: items,
      initialIndex: initialIndex.clamp(0, items.length - 1),
      cache: cache ?? VerifiedImageCache(),
    ),
  );
}

class _MediaGalleryDialog extends StatefulWidget {
  const _MediaGalleryDialog({
    required this.items,
    required this.initialIndex,
    required this.cache,
  });

  final List<MediaGalleryItem> items;
  final int initialIndex;
  final VerifiedImageCache cache;

  @override
  State<_MediaGalleryDialog> createState() => _MediaGalleryDialogState();
}

class _MediaGalleryDialogState extends State<_MediaGalleryDialog> {
  late final PageController _page = PageController(
    initialPage: widget.initialIndex,
  );
  final FocusNode _focus = FocusNode(debugLabel: 'Media gallery');
  late int _index = widget.initialIndex;

  @override
  void dispose() {
    _page.dispose();
    _focus.dispose();
    super.dispose();
  }

  void _step(int delta) {
    final target = _index + delta;
    if (target < 0 || target >= widget.items.length) return;
    _page.animateToPage(
      target,
      duration: const Duration(milliseconds: 200),
      curve: Curves.easeOutCubic,
    );
  }

  @override
  Widget build(BuildContext context) {
    final current = widget.items[_index];
    return Dialog.fullscreen(
      backgroundColor: Colors.black,
      child: Focus(
        autofocus: true,
        focusNode: _focus,
        onKeyEvent: (_, event) {
          if (event is! KeyDownEvent) return KeyEventResult.ignored;
          if (event.logicalKey == LogicalKeyboardKey.escape) {
            Navigator.pop(context);
            return KeyEventResult.handled;
          }
          if (event.logicalKey == LogicalKeyboardKey.arrowLeft) {
            _step(-1);
            return KeyEventResult.handled;
          }
          if (event.logicalKey == LogicalKeyboardKey.arrowRight) {
            _step(1);
            return KeyEventResult.handled;
          }
          return KeyEventResult.ignored;
        },
        child: SafeArea(
          child: Stack(
            fit: StackFit.expand,
            children: [
              PageView.builder(
                controller: _page,
                itemCount: widget.items.length,
                onPageChanged: (value) => setState(() => _index = value),
                itemBuilder: (context, idx) {
                  final item = widget.items[idx];
                  return _GalleryImagePage(item: item, cache: widget.cache);
                },
              ),
              Positioned(
                top: 0,
                left: 0,
                right: 0,
                child: Container(
                  color: Colors.black54,
                  padding: const EdgeInsets.symmetric(
                    horizontal: 8,
                    vertical: 6,
                  ),
                  child: Row(
                    children: [
                      IconButton(
                        tooltip: 'Close gallery',
                        color: Colors.white,
                        icon: const Icon(Icons.close_rounded),
                        onPressed: () => Navigator.pop(context),
                      ),
                      const SizedBox(width: 8),
                      Expanded(
                        child: Text(
                          current.name,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                            color: Colors.white,
                            fontWeight: FontWeight.w600,
                          ),
                        ),
                      ),
                      if (widget.items.length > 1)
                        Padding(
                          padding: const EdgeInsets.symmetric(horizontal: 12),
                          child: Text(
                            '${_index + 1} / ${widget.items.length}',
                            style: const TextStyle(color: Colors.white70),
                          ),
                        ),
                      if (current.onOpen != null)
                        IconButton(
                          tooltip: 'Open externally',
                          color: Colors.white,
                          icon: const Icon(Icons.open_in_new),
                          onPressed: current.onOpen,
                        ),
                    ],
                  ),
                ),
              ),
              if (widget.items.length > 1 && _index > 0)
                Align(
                  alignment: Alignment.centerLeft,
                  child: IconButton.filled(
                    tooltip: 'Previous image',
                    style: IconButton.styleFrom(
                      backgroundColor: Colors.black54,
                      foregroundColor: Colors.white,
                    ),
                    icon: const Icon(Icons.chevron_left_rounded),
                    onPressed: () => _step(-1),
                  ),
                ),
              if (widget.items.length > 1 && _index + 1 < widget.items.length)
                Align(
                  alignment: Alignment.centerRight,
                  child: IconButton.filled(
                    tooltip: 'Next image',
                    style: IconButton.styleFrom(
                      backgroundColor: Colors.black54,
                      foregroundColor: Colors.white,
                    ),
                    icon: const Icon(Icons.chevron_right_rounded),
                    onPressed: () => _step(1),
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }
}

class _GalleryImagePage extends StatefulWidget {
  const _GalleryImagePage({required this.item, required this.cache});

  final MediaGalleryItem item;
  final VerifiedImageCache cache;

  @override
  State<_GalleryImagePage> createState() => _GalleryImagePageState();
}

class _GalleryImagePageState extends State<_GalleryImagePage> {
  late Future<Uint8List> _bytes;

  @override
  void initState() {
    super.initState();
    _bytes = widget.cache.load(widget.item.cacheKey, widget.item.fetch);
  }

  @override
  Widget build(BuildContext context) => FutureBuilder<Uint8List>(
    future: _bytes,
    builder: (context, snapshot) {
      if (snapshot.hasData) {
        return InteractiveViewer(
          minScale: 0.5,
          maxScale: 5.0,
          child: Center(
            child: Image.memory(
              snapshot.data!,
              fit: BoxFit.contain,
              semanticLabel: widget.item.name,
            ),
          ),
        );
      }
      if (snapshot.hasError) {
        return Center(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              const Icon(
                Icons.broken_image_outlined,
                color: Colors.white70,
                size: 40,
              ),
              const SizedBox(height: 12),
              TextButton.icon(
                style: TextButton.styleFrom(foregroundColor: Colors.white),
                onPressed: () => setState(() {
                  widget.cache.evict(widget.item.cacheKey);
                  _bytes = widget.cache.load(
                    widget.item.cacheKey,
                    widget.item.fetch,
                  );
                }),
                icon: const Icon(Icons.refresh),
                label: const Text('Retry'),
              ),
            ],
          ),
        );
      }
      return const Center(
        child: CircularProgressIndicator(color: Colors.white),
      );
    },
  );
}
