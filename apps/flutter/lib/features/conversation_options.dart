part of 'conversation.dart';

class _ChatOption {
  const _ChatOption(
    this.id,
    this.label,
    this.icon, {
    this.enabled,
    this.destructive = false,
  });

  final String id;
  final String label;
  final IconData icon;
  final bool? enabled;
  final bool destructive;

  String get actionLabel => enabled == null
      ? label
      : 'Turn ${enabled! ? 'off' : 'on'} ${label[0].toLowerCase()}${label.substring(1)}';
}

class _ChatOptionsSheet extends StatelessWidget {
  const _ChatOptionsSheet({
    required this.title,
    required this.calls,
    required this.groups,
  });

  final String title;
  final List<_ChatOption> calls;
  final List<List<_ChatOption>> groups;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    void select(_ChatOption option) => Navigator.pop(context, option.id);
    return SafeArea(
      top: false,
      child: SingleChildScrollView(
        padding: const EdgeInsets.fromLTRB(16, 0, 16, 20),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Row(
              children: [
                const SizedBox(width: 8),
                Expanded(
                  child: Semantics(
                    header: true,
                    child: Text(
                      title,
                      maxLines: 2,
                      overflow: TextOverflow.ellipsis,
                      style: theme.textTheme.titleLarge,
                    ),
                  ),
                ),
                IconButton(
                  tooltip: MaterialLocalizations.of(context).closeButtonTooltip,
                  icon: const Icon(Icons.close_rounded),
                  onPressed: () => Navigator.pop(context),
                ),
              ],
            ),
            const SizedBox(height: 12),
            LayoutBuilder(
              builder: (context, constraints) {
                final stacked =
                    constraints.maxWidth < 310 ||
                    MediaQuery.textScalerOf(context).scale(14) > 17;
                final buttons = [
                  for (final call in calls)
                    FilledButton.tonalIcon(
                      style: FilledButton.styleFrom(
                        minimumSize: const Size(0, 50),
                        backgroundColor: colors.primary.withValues(alpha: .12),
                        foregroundColor: colors.primary,
                        backgroundBuilder: (_, _, child) => child!,
                        padding: const EdgeInsets.symmetric(
                          horizontal: 8,
                          vertical: 12,
                        ),
                        shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(16),
                        ),
                      ),
                      onPressed: () => select(call),
                      icon: Icon(call.icon, size: 20),
                      label: Text(call.label, textAlign: TextAlign.center),
                    ),
                ];
                if (stacked) {
                  return Column(
                    spacing: 8,
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: buttons,
                  );
                }
                return Row(
                  spacing: 10,
                  children: [
                    for (final button in buttons) Expanded(child: button),
                  ],
                );
              },
            ),
            for (final group in groups)
              if (group.isNotEmpty) ...[
                const SizedBox(height: 14),
                Material(
                  color: group.every((item) => item.destructive)
                      ? colors.errorContainer
                      : colors.surfaceContainerHigh,
                  borderRadius: BorderRadius.circular(18),
                  clipBehavior: Clip.antiAlias,
                  child: Column(
                    children: [
                      for (final option in group)
                        if (option.enabled case final bool enabled)
                          SwitchListTile(
                            contentPadding: const EdgeInsets.symmetric(
                              horizontal: 16,
                            ),
                            secondary: Icon(option.icon, size: 21),
                            title: Text(
                              option.label,
                              style: theme.textTheme.bodyLarge,
                            ),
                            value: enabled,
                            onChanged: (_) => select(option),
                          )
                        else
                          ListTile(
                            contentPadding: const EdgeInsets.symmetric(
                              horizontal: 16,
                            ),
                            minTileHeight: 50,
                            leading: Icon(option.icon, size: 21),
                            title: Text(option.label),
                            titleTextStyle: theme.textTheme.bodyLarge,
                            textColor: option.destructive
                                ? colors.onErrorContainer
                                : colors.onSurface,
                            iconColor: option.destructive
                                ? colors.onErrorContainer
                                : colors.onSurfaceVariant,
                            trailing: option.destructive
                                ? null
                                : Icon(
                                    Icons.chevron_right_rounded,
                                    size: 20,
                                    color: colors.outline,
                                  ),
                            onTap: () => select(option),
                          ),
                    ],
                  ),
                ),
              ],
          ],
        ),
      ),
    );
  }
}
