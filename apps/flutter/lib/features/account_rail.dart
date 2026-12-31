// ignore: deprecated_member_use
import 'package:flutter/material.dart';

import '../app.dart' show perform, records;
import '../bridge.dart';
import '../design.dart';

/// Vertical account switcher rail displayed on wide layouts when 2+ accounts exist.
class AccountRail extends StatelessWidget {
  const AccountRail({super.key, required this.bridge});

  final WaddleBridge bridge;

  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    final data = bridge.topic('accounts');
    final accounts = records(data['accounts']);
    if (accounts.length < 2) {
      return const SizedBox.shrink();
    }
    final adding = data['adding'] == true;
    return Material(
      color: colors.surfaceContainerLowest,
      child: Container(
        width: 60,
        decoration: BoxDecoration(
          border: Border(right: BorderSide(color: colors.outlineVariant)),
        ),
        child: Column(
          children: [
            const SizedBox(height: 10),
            Expanded(
              child: ListView.separated(
                padding: const EdgeInsets.symmetric(vertical: 4),
                itemCount: accounts.length,
                separatorBuilder: (_, _) => const SizedBox(height: 8),
                itemBuilder: (context, index) {
                  final account = accounts[index];
                  final id = '${account['id'] ?? ''}';
                  final name =
                      '${account['name'] ?? account['jid'] ?? 'Account'}';
                  final jid = '${account['jid'] ?? ''}';
                  final active = !adding && account['active'] == true;
                  final connected = account['connected'] == true;
                  final paused = account['paused'] == true;
                  final unread = (account['unread'] as num?)?.toInt() ?? 0;
                  final hasCall = account['hasCall'] == true;
                  return Tooltip(
                    message: jid.isEmpty ? name : '$name ($jid)',
                    child: InkWell(
                      onTap: () => perform(
                        context,
                        () => bridge.invoke('account.switch', {'id': id}),
                      ),
                      borderRadius: BorderRadius.circular(12),
                      child: SizedBox(
                        height: 48,
                        child: Stack(
                          alignment: Alignment.center,
                          children: [
                            if (active)
                              Positioned(
                                left: 0,
                                top: 10,
                                bottom: 10,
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
                                borderRadius: BorderRadius.circular(14),
                                border: active
                                    ? Border.all(
                                        color: colors.primary,
                                        width: 2,
                                      )
                                    : null,
                              ),
                              child: Opacity(
                                opacity: paused ? 0.6 : 1.0,
                                child: WaddleAvatar(name: name, size: 36),
                              ),
                            ),
                            Positioned(
                              right: 8,
                              bottom: 4,
                              child: Container(
                                width: 10,
                                height: 10,
                                decoration: BoxDecoration(
                                  shape: BoxShape.circle,
                                  color: connected
                                      ? Colors.green
                                      : paused
                                      ? colors.outline
                                      : colors.tertiary,
                                  border: Border.all(
                                    color: colors.surfaceContainerLowest,
                                    width: 1.5,
                                  ),
                                ),
                              ),
                            ),
                            if (unread > 0)
                              Positioned(
                                right: 6,
                                top: 2,
                                child: Badge(
                                  label: Text(unread > 99 ? '99+' : '$unread'),
                                  backgroundColor: colors.error,
                                  textColor: colors.onError,
                                ),
                              ),
                            if (hasCall)
                              Positioned(
                                left: 8,
                                top: 2,
                                child: Icon(
                                  Icons.phone_in_talk,
                                  size: 14,
                                  color: colors.tertiary,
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
                tooltip: 'Add account',
                icon: const Icon(Icons.add_circle_outline),
                onPressed: () =>
                    perform(context, () => bridge.invoke('account.add')),
              ),
            ),
          ],
        ),
      ),
    );
  }
}
