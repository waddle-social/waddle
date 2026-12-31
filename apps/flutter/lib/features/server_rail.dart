// ignore: deprecated_member_use
import 'package:flutter/material.dart';

import '../app.dart' show records;
import '../bridge.dart';
import '../design.dart';

/// Desktop server rail displayed beside the sidebar when connected to 2+ servers.
class ServerRail extends StatelessWidget {
  const ServerRail({
    super.key,
    required this.bridge,
    required this.selectedDomain,
    required this.onSelectServer,
    required this.onBrowseRemote,
  });

  final WaddleBridge bridge;
  final String? selectedDomain;
  final ValueChanged<String> onSelectServer;
  final VoidCallback onBrowseRemote;

  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    final servers = records(bridge.home['servers']);
    final hasRemote =
        servers.length >= 2 || servers.any((s) => s['unreachable'] == true);
    if (!hasRemote) {
      return const SizedBox.shrink();
    }
    final activeDomain =
        selectedDomain ??
        bridge.home['homeDomain'] as String? ??
        servers.firstOrNull?['domain'] as String?;

    return Material(
      color: colors.surfaceContainerLow,
      child: Container(
        width: 54,
        decoration: BoxDecoration(
          border: Border(right: BorderSide(color: colors.outlineVariant)),
        ),
        child: Column(
          children: [
            const SizedBox(height: 10),
            Expanded(
              child: ListView.separated(
                padding: const EdgeInsets.symmetric(vertical: 4),
                itemCount: servers.length,
                separatorBuilder: (_, _) => const SizedBox(height: 8),
                itemBuilder: (context, index) {
                  final server = servers[index];
                  final domain = '${server['domain'] ?? ''}';
                  final name = '${server['name'] ?? domain}';
                  final selected = domain == activeDomain;
                  final unread = (server['unread'] as num?)?.toInt() ?? 0;
                  final unreachable = server['unreachable'] == true;
                  return Tooltip(
                    message: unreachable
                        ? '$name ($domain) — unreachable'
                        : '$name ($domain)',
                    child: InkWell(
                      onTap: () => onSelectServer(domain),
                      borderRadius: BorderRadius.circular(12),
                      child: SizedBox(
                        height: 44,
                        child: Stack(
                          alignment: Alignment.center,
                          children: [
                            if (selected)
                              Positioned(
                                left: 0,
                                top: 8,
                                bottom: 8,
                                child: Container(
                                  width: 3,
                                  decoration: BoxDecoration(
                                    color: colors.primary,
                                    borderRadius: const BorderRadius.horizontal(
                                      right: Radius.circular(3),
                                    ),
                                  ),
                                ),
                              ),
                            Container(
                              padding: const EdgeInsets.all(2),
                              decoration: BoxDecoration(
                                borderRadius: BorderRadius.circular(12),
                                border: selected
                                    ? Border.all(
                                        color: colors.primary,
                                        width: 2,
                                      )
                                    : null,
                              ),
                              child: WaddleAvatar(name: name, size: 32),
                            ),
                            if (unread > 0)
                              Positioned(
                                right: 4,
                                top: 2,
                                child: Badge(
                                  label: Text(unread > 99 ? '99+' : '$unread'),
                                  backgroundColor: colors.error,
                                  textColor: colors.onError,
                                ),
                              ),
                            if (unreachable)
                              Positioned(
                                right: 4,
                                bottom: 2,
                                child: Icon(
                                  Icons.warning_amber_rounded,
                                  size: 14,
                                  color: colors.error,
                                ),
                              ),
                          ],
                        ),
                      ),
                    ),
                  );
                },
              ),
            ),
            const Divider(height: 1),
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 8),
              child: IconButton(
                tooltip: 'Remote communities',
                icon: const Icon(Icons.public),
                onPressed: onBrowseRemote,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

/// Compact server selector banner with elsewhere unread counts on narrow viewports.
class CompactServerSwitcher extends StatelessWidget {
  const CompactServerSwitcher({
    super.key,
    required this.servers,
    required this.selectedDomain,
    required this.onSelectServer,
  });

  final List<Map<String, dynamic>> servers;
  final String? selectedDomain;
  final ValueChanged<String> onSelectServer;

  @override
  Widget build(BuildContext context) {
    if (servers.length < 2) {
      return const SizedBox.shrink();
    }
    final activeDomain = selectedDomain ?? servers.first['domain'] as String?;
    final current = servers.firstWhere(
      (s) => s['domain'] == activeDomain,
      orElse: () => servers.first,
    );
    final elsewhereUnread = servers
        .where((s) => s['domain'] != activeDomain)
        .fold<int>(0, (sum, s) => sum + ((s['unread'] as num?)?.toInt() ?? 0));
    final colors = Theme.of(context).colorScheme;
    return Padding(
      padding: const EdgeInsets.fromLTRB(10, 0, 10, 6),
      child: OutlinedButton(
        onPressed: () async {
          final picked = await showModalBottomSheet<String>(
            context: context,
            showDragHandle: true,
            builder: (context) => SafeArea(
              child: ListView(
                shrinkWrap: true,
                children: [
                  const ListTile(title: Text('Servers')),
                  for (final s in servers)
                    ListTile(
                      leading: WaddleAvatar(
                        name: '${s['name'] ?? s['domain']}',
                        size: 32,
                      ),
                      title: Text('${s['name'] ?? s['domain']}'),
                      subtitle: Text(
                        s['unreachable'] == true
                            ? '${s['domain']} · Unreachable'
                            : '${s['domain']}',
                      ),
                      trailing: ((s['unread'] as num?)?.toInt() ?? 0) > 0
                          ? Badge(label: Text('${s['unread']}'))
                          : s['domain'] == activeDomain
                          ? const Icon(Icons.check)
                          : null,
                      onTap: () => Navigator.pop(context, '${s['domain']}'),
                    ),
                ],
              ),
            ),
          );
          if (picked != null) {
            onSelectServer(picked);
          }
        },
        style: OutlinedButton.styleFrom(
          padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 8),
        ),
        child: Row(
          children: [
            const Icon(Icons.dns_outlined, size: 17),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                '${current['name'] ?? current['domain']}',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
              ),
            ),
            if (elsewhereUnread > 0)
              Badge(
                label: Text('Elsewhere $elsewhereUnread'),
                backgroundColor: colors.secondaryContainer,
                textColor: colors.onSecondaryContainer,
              ),
            const SizedBox(width: 4),
            const Icon(Icons.expand_more, size: 18),
          ],
        ),
      ),
    );
  }
}
