// ignore: deprecated_member_use
import 'package:flutter/material.dart';

/// Compact indicator showing when a peer or message author lives on another host.
class RemoteHostBadge extends StatelessWidget {
  const RemoteHostBadge({
    super.key,
    required this.host,
    this.compact = false,
    this.color,
  });

  final String host;
  final bool compact;
  final Color? color;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    final style =
        (compact
                ? Theme.of(context).textTheme.labelSmall
                : Theme.of(context).textTheme.bodySmall)
            ?.copyWith(color: color ?? scheme.onSurfaceVariant);
    return Tooltip(
      message: 'On $host',
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Text('· ', style: style),
          Icon(
            Icons.public,
            size: compact ? 12 : 13,
            color: color ?? scheme.onSurfaceVariant,
          ),
          const SizedBox(width: 3),
          Flexible(
            child: Text(
              host,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: style,
            ),
          ),
        ],
      ),
    );
  }
}
