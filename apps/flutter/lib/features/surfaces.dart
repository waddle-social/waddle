import 'dart:async';
import 'dart:ui' show ViewFocusEvent, ViewFocusState;

// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../bridge.dart';
import '../design.dart';
import '../runtime/name_cache.dart';
import 'peer_avatar.dart';
import 'remote_host_badge.dart';
import 'surfaces_vocabulary.dart';
import 'call_quality_sheet.dart';

part 'admin_console.dart';
part 'admin_directory.dart';
part 'admin_forms.dart';
part 'call_background_picker.dart';
part 'call_audio_mixer.dart';
part 'call_shortcuts.dart';

Map<String, dynamic> _map(dynamic value) => value is Map
    ? value.map((key, value) => MapEntry(key.toString(), value))
    : <String, dynamic>{};
List<Map<String, dynamic>> _rows(dynamic value) => value is List
    ? value.whereType<Map>().map(_map).toList()
    : <Map<String, dynamic>>[];
String _text(dynamic value, [String fallback = '']) =>
    value?.toString() ?? fallback;

Future<dynamic> _command(
  BuildContext context,
  WaddleBridge bridge,
  String method, [
  Map<String, dynamic> args = const {},
]) async {
  try {
    return await bridge.invoke(method, args);
  } catch (error) {
    if (context.mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(
          content: Text(
            error is PlatformException
                ? error.message ?? 'The action could not be completed.'
                : error.toString(),
          ),
        ),
      );
    }
    return null;
  }
}

class _Section extends StatelessWidget {
  const _Section(this.title, this.children);
  final String title;
  final List<Widget> children;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.fromLTRB(20, 26, 20, 0),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        WaddleSectionHeading(title: title),
        const SizedBox(height: 12),
        WaddlePanel(
          padding: EdgeInsets.zero,
          child: ListTileTheme(
            data: ListTileThemeData(
              contentPadding: const EdgeInsets.symmetric(
                horizontal: 18,
                vertical: 8,
              ),
              minVerticalPadding: 12,
              minLeadingWidth: 40,
              horizontalTitleGap: 14,
              iconColor: Theme.of(context).colorScheme.primary,
            ),
            child: Column(
              children: [
                for (var i = 0; i < children.length; i++) ...[
                  if (i != 0)
                    Padding(
                      padding: const EdgeInsets.symmetric(horizontal: 18),
                      child: Divider(
                        height: 1,
                        color: Theme.of(
                          context,
                        ).colorScheme.outlineVariant.withValues(alpha: .55),
                      ),
                    ),
                  children[i],
                ],
              ],
            ),
          ),
        ),
      ],
    ),
  );
}

class _PageIntro extends StatelessWidget {
  const _PageIntro(this.title, this.detail, {this.eyebrow});
  final String title, detail;
  final String? eyebrow;
  @override
  Widget build(BuildContext context) {
    final compact =
        MediaQuery.sizeOf(context).width <= 360 &&
        MediaQuery.textScalerOf(context).scale(16) > 24;
    final type = Theme.of(context).textTheme;
    return Padding(
      padding: EdgeInsets.fromLTRB(24, compact ? 4 : 14, 24, compact ? 16 : 24),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          if (eyebrow != null) ...[
            Text(
              eyebrow!.toUpperCase(),
              style: Theme.of(context).textTheme.labelSmall?.copyWith(
                letterSpacing: 1.6,
                fontWeight: FontWeight.w800,
                color: Theme.of(context).colorScheme.primary,
              ),
            ),
            const SizedBox(height: 10),
          ],
          Text(
            compact ? title.replaceAll('\n', ' ') : title,
            style: (compact ? type.headlineSmall : type.headlineLarge)
                ?.copyWith(fontWeight: FontWeight.w800, letterSpacing: -1.2),
          ),
          const SizedBox(height: 10),
          Text(
            detail,
            style: (compact ? type.bodyMedium : type.bodyLarge)?.copyWith(
              height: 1.5,
              color: Theme.of(context).colorScheme.onSurfaceVariant,
            ),
          ),
        ],
      ),
    );
  }
}

class _SettingIcon extends StatelessWidget {
  const _SettingIcon(this.icon);
  final IconData icon;
  @override
  Widget build(BuildContext context) => Container(
    width: 40,
    height: 40,
    decoration: BoxDecoration(
      color: Theme.of(context).colorScheme.primaryContainer,
      borderRadius: BorderRadius.circular(13),
    ),
    child: Icon(
      icon,
      size: 21,
      color: Theme.of(context).colorScheme.onPrimaryContainer,
    ),
  );
}

class _SettingsGroup extends StatelessWidget {
  const _SettingsGroup(this.title, this.children);
  final String title;
  final List<Widget> children;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    return Padding(
      padding: const EdgeInsets.fromLTRB(16, 18, 16, 4),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: const EdgeInsetsDirectional.only(start: 4, bottom: 10),
            child: Semantics(
              header: true,
              child: Text(title, style: theme.textTheme.titleMedium),
            ),
          ),
          Material(
            color: colors.surfaceContainer,
            borderRadius: BorderRadius.circular(20),
            clipBehavior: Clip.antiAlias,
            child: ListTileTheme(
              data: ListTileThemeData(
                contentPadding: const EdgeInsets.symmetric(
                  horizontal: 16,
                  vertical: 4,
                ),
                minLeadingWidth: 24,
                horizontalTitleGap: 12,
                iconColor: colors.primary,
                titleTextStyle: theme.textTheme.titleSmall,
                subtitleTextStyle: theme.textTheme.bodySmall?.copyWith(
                  color: colors.onSurfaceVariant,
                ),
              ),
              child: Column(
                children: [
                  for (final (index, child) in children.indexed) ...[
                    if (index > 0)
                      Divider(
                        height: 1,
                        indent: 16,
                        endIndent: 16,
                        color: colors.outlineVariant.withValues(alpha: .55),
                      ),
                    child,
                  ],
                ],
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _SettingChoice extends StatelessWidget {
  const _SettingChoice({
    required this.title,
    required this.icon,
    required this.value,
    required this.choices,
    required this.onChanged,
    this.detail,
  });
  final String title, value;
  final String? detail;
  final IconData icon;
  final Map<String, String> choices;
  final ValueChanged<String> onChanged;
  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    return Padding(
      padding: const EdgeInsets.all(16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              Icon(icon, color: colors.primary),
              const SizedBox(width: 12),
              Expanded(child: Text(title, style: theme.textTheme.titleSmall)),
            ],
          ),
          if (detail != null)
            Padding(
              padding: const EdgeInsetsDirectional.only(start: 36, top: 4),
              child: Text(detail!, style: theme.textTheme.bodySmall),
            ),
          const SizedBox(height: 12),
          LayoutBuilder(
            builder: (context, constraints) {
              final stacked =
                  choices.length > 3 ||
                  constraints.maxWidth <
                      MediaQuery.textScalerOf(context).scale(14) * 20;
              if (stacked) {
                return RadioGroup<String>(
                  groupValue: value,
                  onChanged: (selection) {
                    if (selection != null) onChanged(selection);
                  },
                  child: Column(
                    children: [
                      for (final entry in choices.entries)
                        RadioListTile<String>(
                          contentPadding: EdgeInsets.zero,
                          title: Text(entry.value),
                          value: entry.key,
                        ),
                    ],
                  ),
                );
              }
              return SegmentedButton<String>(
                expandedInsets: EdgeInsets.zero,
                style: SegmentedButton.styleFrom(
                  shape: RoundedRectangleBorder(
                    borderRadius: BorderRadius.circular(14),
                  ),
                  side: BorderSide.none,
                  foregroundColor: colors.onSurfaceVariant,
                  backgroundColor: colors.surfaceContainerHigh,
                  selectedBackgroundColor: colors.primary,
                  selectedForegroundColor: colors.onPrimary,
                  minimumSize: const Size(0, 48),
                  textStyle: theme.textTheme.labelLarge,
                  padding: const EdgeInsets.symmetric(
                    horizontal: 4,
                    vertical: 8,
                  ),
                ),
                selectedIcon: const Icon(Icons.check_rounded, size: 16),
                segments: [
                  for (final entry in choices.entries)
                    ButtonSegment(
                      value: entry.key,
                      label: Text(entry.value, textAlign: TextAlign.center),
                    ),
                ],
                selected: {value},
                onSelectionChanged: (selection) => onChanged(selection.single),
              );
            },
          ),
        ],
      ),
    );
  }
}

class _Empty extends StatelessWidget {
  const _Empty(this.icon, this.title, this.detail);
  final IconData icon;
  final String title, detail;
  @override
  Widget build(BuildContext context) => Center(
    child: SingleChildScrollView(
      child: Padding(
        padding: const EdgeInsets.all(32),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            SizedBox(
              width: 132,
              height: 120,
              child: Stack(
                alignment: Alignment.center,
                children: [
                  Positioned.fill(
                    child: WaddleMotif(
                      color: Theme.of(context).colorScheme.primaryContainer,
                    ),
                  ),
                  Container(
                    width: 68,
                    height: 68,
                    decoration: BoxDecoration(
                      color: Theme.of(
                        context,
                      ).colorScheme.surfaceContainerLowest,
                      borderRadius: BorderRadius.circular(24),
                      border: Border.all(
                        color: Theme.of(context).colorScheme.outlineVariant,
                      ),
                    ),
                    child: Icon(
                      icon,
                      size: 30,
                      color: Theme.of(context).colorScheme.primary,
                    ),
                  ),
                ],
              ),
            ),
            const SizedBox(height: 24),
            Text(
              title,
              style: Theme.of(
                context,
              ).textTheme.headlineSmall?.copyWith(fontWeight: FontWeight.w800),
              textAlign: TextAlign.center,
            ),
            const SizedBox(height: 10),
            ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 320),
              child: Text(
                detail,
                textAlign: TextAlign.center,
                style: Theme.of(context).textTheme.bodyLarge?.copyWith(
                  height: 1.5,
                  color: Theme.of(context).colorScheme.onSurfaceVariant,
                ),
              ),
            ),
          ],
        ),
      ),
    ),
  );
}

class PersonAvatar extends StatelessWidget {
  const PersonAvatar({
    super.key,
    required this.name,
    this.radius = 22,
    this.bytes,
  });
  final String name;
  final double radius;
  final Uint8List? bytes;
  @override
  Widget build(BuildContext context) =>
      WaddleAvatar(name: name, bytes: bytes, size: radius * 2);
}

class _DirectoryRow extends StatelessWidget {
  const _DirectoryRow({
    required this.bridge,
    required this.jid,
    required this.name,
    required this.detail,
    this.remoteHost,
    this.trailing,
    this.onTap,
    this.online = false,
  });
  final WaddleBridge bridge;
  final String jid, name, detail;
  final String? remoteHost;
  final Widget? trailing;
  final VoidCallback? onTap;
  final bool online;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.fromLTRB(20, 0, 20, 10),
    child: WaddlePanel(
      padding: const EdgeInsets.all(16),
      onTap: onTap,
      child: Row(
        children: [
          PeerAvatar(
            bridge: bridge,
            jid: jid,
            name: name,
            size: 46,
            online: online,
          ),
          const SizedBox(width: 14),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Wrap(
                  crossAxisAlignment: WrapCrossAlignment.center,
                  spacing: 6,
                  children: [
                    Text(
                      name,
                      style: Theme.of(context).textTheme.titleMedium?.copyWith(
                        fontWeight: FontWeight.w800,
                      ),
                    ),
                    if (remoteHost != null)
                      RemoteHostBadge(host: remoteHost!, compact: true),
                  ],
                ),
                if (detail.isNotEmpty) ...[
                  const SizedBox(height: 5),
                  Text(
                    detail,
                    style: Theme.of(context).textTheme.bodySmall?.copyWith(
                      color: Theme.of(context).colorScheme.onSurfaceVariant,
                      height: 1.5,
                    ),
                  ),
                ],
              ],
            ),
          ),
          if (trailing != null) ...[const SizedBox(width: 8), trailing!],
        ],
      ),
    ),
  );
}

class SettingsScreen extends StatelessWidget {
  const SettingsScreen({super.key, required this.bridge});
  final WaddleBridge bridge;
  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: bridge,
    builder: (context, _) {
      final prefs = bridge.preferences;
      final delivery = {
        ...prefs,
        ..._map(prefs['delivery']),
        ...bridge.topic('delivery'),
      };
      void set(String key, dynamic value) {
        _command(context, bridge, 'preferences.set', {
          'key': key,
          'value': value,
        });
      }

      Widget toggle(
        String title,
        String detail,
        String key, {
        bool fallback = true,
      }) => SwitchListTile(
        secondary: Icon(switch (key) {
          'wallpaperColors' => Icons.color_lens_outlined,
          'notificationsEnabled' => Icons.notifications_none_rounded,
          'messageSoundsEnabled' => Icons.volume_up_outlined,
          _ => Icons.done_all_rounded,
        }),
        title: Text(title),
        subtitle: Text(detail),
        value: prefs[key] as bool? ?? fallback,
        onChanged: (value) => set(key, value),
      );
      final inset = ((MediaQuery.sizeOf(context).width - 680) / 2).clamp(
        0.0,
        double.infinity,
      );
      return Scaffold(
        appBar: AppBar(title: const Text('Preferences')),
        body: ListView(
          padding: EdgeInsets.fromLTRB(inset, 0, inset, 32),
          children: [
            _SettingsGroup('Appearance', [
              _SettingChoice(
                title: 'Theme',
                icon: Icons.contrast_rounded,
                value: _text(prefs['theme'], 'system'),
                choices: const {
                  'system': 'System',
                  'light': 'Light',
                  'dark': 'Dark',
                },
                onChanged: (value) => set('theme', value),
              ),
              toggle(
                'Wallpaper colors',
                'Match your device palette.',
                'wallpaperColors',
                fallback: false,
              ),
              _SettingChoice(
                title: 'Timeline',
                icon: Icons.swap_vert_rounded,
                value: _text(prefs['timeline'], 'chat'),
                choices: const {
                  'chat': 'Newest last',
                  'social': 'Newest first',
                },
                onChanged: (value) => set('timeline', value),
              ),
              _SettingChoice(
                title: 'Servers on this device',
                icon: Icons.dns_outlined,
                value: _text(prefs['serversView'], 'together'),
                choices: const {
                  'together': 'All together',
                  'one': 'One at a time',
                },
                onChanged: (value) => set('serversView', value),
              ),
            ]),
            _SettingsGroup('Notifications & privacy', [
              toggle(
                'Notifications',
                'Notify me about new messages.',
                'notificationsEnabled',
              ),
              toggle(
                'Message sounds',
                'Play sounds for new messages.',
                'messageSoundsEnabled',
              ),
              toggle(
                'Read receipts',
                'Let people know when you read a message.',
                'readReceiptsEnabled',
              ),
              if (delivery['localDeliveryOnly'] != true)
                ListTile(
                  leading: const Icon(Icons.notifications_active_outlined),
                  title: const Text('Notification settings'),
                  trailing: const Icon(Icons.open_in_new_rounded),
                  onTap: () => _command(context, bridge, 'push.settings'),
                ),
            ]),
            _SettingsGroup('Background delivery', [
              ListTile(
                leading: const Icon(Icons.cloud_done_outlined),
                title: Text(
                  _text(delivery['distributorLabel'], 'Push delivery'),
                ),
                subtitle: Text(
                  _text(
                    delivery['status'] ?? delivery['pushStatus'],
                    'Checking delivery status',
                  ),
                ),
                trailing: delivery['localDeliveryOnly'] == true
                    ? null
                    : const Icon(Icons.chevron_right_rounded),
                onTap: delivery['localDeliveryOnly'] == true
                    ? null
                    : () async {
                        if (delivery['fcmAvailable'] != true) {
                          await _command(context, bridge, 'push.choose');
                          return;
                        }
                        final method = await showModalBottomSheet<String>(
                          context: context,
                          showDragHandle: true,
                          builder: (context) => SafeArea(
                            child: Column(
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                ListTile(
                                  leading: const Icon(
                                    Icons.notifications_outlined,
                                  ),
                                  title: const Text('Google Play push'),
                                  onTap: () =>
                                      Navigator.pop(context, 'push.fcm'),
                                ),
                                ListTile(
                                  leading: const Icon(Icons.cloud_outlined),
                                  title: const Text('UnifiedPush distributor'),
                                  onTap: () =>
                                      Navigator.pop(context, 'push.choose'),
                                ),
                              ],
                            ),
                          ),
                        );
                        if (method != null && context.mounted) {
                          await _command(context, bridge, method);
                        }
                      },
              ),
              if (delivery['stayConnectedSupported'] == true)
                SwitchListTile(
                  secondary: const Icon(Icons.sync_rounded),
                  title: const Text('Stay connected'),
                  subtitle: const Text(
                    'Keep a background connection for immediate delivery.',
                  ),
                  value: delivery['stayConnected'] == true,
                  onChanged: (value) => set('stayConnected', value),
                ),
            ]),
            _SettingsGroup('Availability', [
              _SettingChoice(
                title: 'Account status',
                icon: Icons.circle_outlined,
                value: _text(bridge.topic('presence')['mode'], 'automatic'),
                detail:
                    'Automatic changes to Away after 10 minutes and Extended away after 30 minutes without input.',
                choices: const {
                  'automatic': 'Automatic',
                  'available': 'Available',
                  'chat': 'Free to chat',
                  'away': 'Away',
                  'dnd': 'Do not disturb',
                },
                onChanged: (value) => _command(
                  context,
                  bridge,
                  'presence.select',
                  {'mode': value},
                ),
              ),
              ListTile(
                leading: const Icon(Icons.sensors_rounded),
                title: const Text('Current presence'),
                subtitle: Text(switch (bridge.topic('presence')['show']) {
                  'chat' => 'Free to chat',
                  'available' => 'Available',
                  'away' => 'Away',
                  'xa' => 'Extended away',
                  'dnd' => 'Do not disturb',
                  _ => 'Offline',
                }),
              ),
            ]),
            Builder(
              builder: (context) {
                final blocked =
                    (bridge.home['blockedJids'] as List? ?? const [])
                        .whereType<String>()
                        .toList();
                return _SettingsGroup('Blocked users', [
                  if (blocked.isEmpty)
                    const ListTile(
                      leading: Icon(Icons.shield_outlined),
                      title: Text('No blocked users'),
                    )
                  else ...[
                    for (final jid in blocked)
                      ListTile(
                        leading: const Icon(Icons.block_outlined),
                        title: Text(jid),
                        trailing: TextButton(
                          onPressed: () => _command(
                            context,
                            bridge,
                            'blocking.unblock',
                            {'jid': jid},
                          ),
                          child: const Text('Unblock'),
                        ),
                      ),
                    ListTile(
                      leading: const Icon(Icons.lock_open_outlined),
                      title: const Text('Unblock all'),
                      onTap: () =>
                          _command(context, bridge, 'blocking.unblockAll'),
                    ),
                  ],
                ]);
              },
            ),
            _SettingsGroup('Account', [
              ListTile(
                leading: const Icon(Icons.person_outline_rounded),
                title: Text(_text(bridge.session['username'], 'Your profile')),
                subtitle: Text(_text(bridge.session['jid'])),
                trailing: const Icon(Icons.chevron_right_rounded),
                onTap: () =>
                    Navigator.of(context).restorablePushNamed('profile'),
              ),
              if (prefs['isCommunityOwner'] == true ||
                  bridge.home['isCommunityOwner'] == true ||
                  (bridge.home['administeredTenants'] as List? ?? const [])
                      .isNotEmpty)
                ListTile(
                  leading: const Icon(Icons.admin_panel_settings_outlined),
                  title: const Text('Community users'),
                  trailing: const Icon(Icons.chevron_right_rounded),
                  onTap: () =>
                      Navigator.of(context).restorablePushNamed('admin'),
                ),
              if (bridge.session['canSwitchAccounts'] == true)
                ListTile(
                  leading: const Icon(Icons.switch_account_outlined),
                  title: const Text('Switch or add account'),
                  onTap: () async {
                    await _command(context, bridge, 'session.park');
                    if (context.mounted) {
                      Navigator.of(context).popUntil((route) => route.isFirst);
                    }
                  },
                ),
              ListTile(
                leading: const Icon(Icons.person_add_alt_1_outlined),
                title: const Text('Add account'),
                onTap: () async {
                  await _command(context, bridge, 'account.add');
                  if (context.mounted) {
                    Navigator.of(context).popUntil((route) => route.isFirst);
                  }
                },
              ),
              for (final account in _rows(bridge.topic('accounts')['accounts']))
                ListTile(
                  leading: WaddleAvatar(
                    name: _text(account['name'], _text(account['jid'])),
                    size: 32,
                    online: account['connected'] == true,
                  ),
                  title: Text(_text(account['name'], _text(account['jid']))),
                  subtitle: Text(
                    [
                      _text(account['jid']),
                      if (account['active'] == true) 'Active',
                      if (account['paused'] == true) 'Paused',
                    ].where((s) => s.isNotEmpty).join(' · '),
                  ),
                  trailing: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      if (((account['unread'] as num?)?.toInt() ?? 0) > 0)
                        Padding(
                          padding: const EdgeInsets.only(right: 6),
                          child: Badge(label: Text('${account['unread']}')),
                        ),
                      IconButton(
                        tooltip: 'Remove account',
                        icon: const Icon(Icons.close_rounded, size: 18),
                        onPressed: () => _command(
                          context,
                          bridge,
                          'account.remove',
                          {'id': account['id']},
                        ),
                      ),
                    ],
                  ),
                  onTap: account['active'] == true
                      ? null
                      : () async {
                          await _command(context, bridge, 'account.switch', {
                            'id': account['id'],
                          });
                          if (context.mounted) {
                            Navigator.of(
                              context,
                            ).popUntil((route) => route.isFirst);
                          }
                        },
                ),
              ListTile(
                leading: Icon(
                  Icons.logout_rounded,
                  color: Theme.of(context).colorScheme.error,
                ),
                title: const Text('Sign out'),
                onTap: () async {
                  final confirmed = await showDialog<bool>(
                    context: context,
                    builder: (context) => AlertDialog(
                      title: const Text('Sign out?'),
                      content: const Text(
                        'You can sign in again to return to your conversations.',
                      ),
                      actions: [
                        TextButton(
                          onPressed: () => Navigator.pop(context, false),
                          child: const Text('Cancel'),
                        ),
                        FilledButton(
                          onPressed: () => Navigator.pop(context, true),
                          child: const Text('Sign out'),
                        ),
                      ],
                    ),
                  );
                  if (confirmed == true && context.mounted) {
                    await _command(context, bridge, 'session.logout');
                    if (context.mounted) {
                      Navigator.of(context).popUntil((route) => route.isFirst);
                    }
                  }
                },
              ),
            ]),
          ],
        ),
      );
    },
  );
}

class ProfileScreen extends StatefulWidget {
  const ProfileScreen({super.key, required this.bridge, this.jid});
  final WaddleBridge bridge;
  final String? jid;
  @override
  State<ProfileScreen> createState() => _ProfileScreenState();
}

class _ProfileScreenState extends State<ProfileScreen> {
  final _form = GlobalKey<FormState>();
  final _fields = <String, TextEditingController>{
    for (final key in ['fullName', 'nickname', 'pronouns', 'note', 'url'])
      key: TextEditingController(),
  };
  bool _loading = true;
  bool _loaded = false;
  bool _saving = false;
  bool _connected = false;
  bool _fetching = false;
  int _readyRevision = 0;
  String? _error;
  Map<String, dynamic> _profile = {};
  bool get _self =>
      widget.jid == null || widget.jid == widget.bridge.session['jid'];
  @override
  void initState() {
    super.initState();
    widget.bridge.addListener(_connectionChanged);
    _connectionChanged();
  }

  @override
  void dispose() {
    widget.bridge.removeListener(_connectionChanged);
    for (final field in _fields.values) {
      field.dispose();
    }
    super.dispose();
  }

  void _connectionChanged() {
    final connected = widget.bridge.topic('connection')['state'] == 'ready';
    if (connected == _connected) return;
    _connected = connected;
    if (connected) {
      _readyRevision++;
      if (!_loaded && !_fetching) unawaited(_load());
    } else if (!_loaded && mounted) {
      setState(() {
        _loading = true;
        _error = null;
      });
    }
  }

  Future<void> _load() async {
    if (_fetching) return;
    if (!_connected) {
      setState(() {
        _loading = true;
        _error = null;
      });
      return;
    }
    final revision = _readyRevision;
    _fetching = true;
    setState(() {
      _loading = true;
      _error = null;
    });
    try {
      final result = await widget.bridge.invokeQuiet('profile.load', {
        if (widget.jid != null) 'jid': widget.jid,
      });
      if (!mounted || !_connected || revision != _readyRevision) {
        return;
      }
      _profile = _map(result);
      if (_profile.isEmpty) {
        _profile = widget.bridge.topic('profile');
      }
      final vcard = {..._profile, ..._map(_profile['vcard'])};
      for (final entry in _fields.entries) {
        entry.value.text = _text(vcard[entry.key]);
      }
      setState(() {
        _loading = false;
        _loaded = true;
      });
    } catch (error) {
      if (mounted && _connected && revision == _readyRevision) {
        setState(() {
          _loading = false;
          _error = error.toString();
        });
      }
    } finally {
      _fetching = false;
      if (mounted && _connected && !_loaded && revision != _readyRevision) {
        unawaited(_load());
      }
    }
  }

  Future<void> _save() async {
    if (!_form.currentState!.validate() || _saving || !_loaded) {
      return;
    }
    setState(() => _saving = true);
    try {
      await widget.bridge.invoke('profile.save', {
        for (final field in _fields.entries) field.key: field.value.text.trim(),
      });
      for (final field in _fields.entries) {
        _profile[field.key] = field.value.text.trim();
      }
      if (mounted) {
        ScaffoldMessenger.of(
          context,
        ).showSnackBar(const SnackBar(content: Text('Profile updated')));
      }
    } catch (error) {
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('Could not save your profile: $error')),
        );
      }
    } finally {
      if (mounted) {
        setState(() => _saving = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(
      title: Text(_self ? 'Your profile' : 'Profile'),
      actions: [
        if (_self)
          IconButton(
            tooltip: 'Revert changes',
            icon: const Icon(Icons.undo_rounded),
            onPressed: _loaded && !_saving
                ? () {
                    for (final entry in _fields.entries) {
                      entry.value.text = _text(_profile[entry.key]);
                    }
                  }
                : null,
          ),
        if (_self)
          TextButton(
            onPressed: _loaded && !_saving ? _save : null,
            child: _saving
                ? const SizedBox.square(
                    dimension: 20,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Text('Save'),
          ),
      ],
    ),
    body: _loading
        ? const Center(child: CircularProgressIndicator())
        : _error != null
        ? Center(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                const Text('Could not load this profile.'),
                const SizedBox(height: 12),
                FilledButton.tonal(
                  onPressed: _load,
                  child: const Text('Try again'),
                ),
              ],
            ),
          )
        : Form(
            key: _form,
            child: ListView(
              padding: const EdgeInsets.fromLTRB(20, 16, 20, 40),
              children: [
                WaddlePanel(
                  color: Theme.of(context).colorScheme.primaryContainer,
                  padding: const EdgeInsets.all(24),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Row(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          AnimatedBuilder(
                            animation: widget.bridge,
                            builder: (context, _) {
                              if (!_self) {
                                return PeerAvatar(
                                  bridge: widget.bridge,
                                  jid: widget.jid!,
                                  name: _fields['fullName']!.text.isEmpty
                                      ? widget.jid!
                                      : _fields['fullName']!.text,
                                  size: 84,
                                );
                              }
                              final bytes = widget.bridge.topic(
                                'profile',
                              )['avatar'];
                              return PersonAvatar(
                                name: _fields['fullName']!.text.isNotEmpty
                                    ? _fields['fullName']!.text
                                    : _text(
                                        widget.jid ??
                                            widget.bridge.session['username'],
                                        'You',
                                      ),
                                radius: 42,
                                bytes: bytes is Uint8List
                                    ? bytes
                                    : bytes is List
                                    ? Uint8List.fromList(bytes.cast<int>())
                                    : null,
                              );
                            },
                          ),
                          const Spacer(),
                          WaddleMark(size: 30),
                        ],
                      ),
                      const SizedBox(height: 24),
                      Text(
                        _self ? 'YOUR CORNER OF WADDLE' : 'A FAMILIAR FACE',
                        style: Theme.of(context).textTheme.labelSmall?.copyWith(
                          letterSpacing: 1.3,
                          fontWeight: FontWeight.w800,
                          color: Theme.of(
                            context,
                          ).colorScheme.onPrimaryContainer,
                        ),
                      ),
                      const SizedBox(height: 10),
                      ValueListenableBuilder<TextEditingValue>(
                        valueListenable: _fields['fullName']!,
                        builder: (context, value, _) => Text(
                          value.text.isNotEmpty
                              ? value.text
                              : _text(
                                  _profile['nickname'] ??
                                      (_self
                                          ? widget.bridge.session['username']
                                          : widget.jid?.split('@').first),
                                  'Your profile',
                                ),
                          style: Theme.of(context).textTheme.headlineMedium
                              ?.copyWith(
                                fontWeight: FontWeight.w800,
                                letterSpacing: -1,
                                color: Theme.of(
                                  context,
                                ).colorScheme.onPrimaryContainer,
                              ),
                        ),
                      ),
                      const SizedBox(height: 10),
                      SelectableText(
                        _text(widget.jid ?? widget.bridge.session['jid']),
                        style: Theme.of(context).textTheme.bodyMedium?.copyWith(
                          color: Theme.of(
                            context,
                          ).colorScheme.onPrimaryContainer,
                        ),
                      ),
                      if (_profile['isRemote'] == true &&
                          _profile['host'] is String) ...[
                        const SizedBox(height: 6),
                        RemoteHostBadge(
                          host: _profile['host'] as String,
                          color: Theme.of(
                            context,
                          ).colorScheme.onPrimaryContainer,
                        ),
                      ],
                      if (_self) ...[
                        const SizedBox(height: 18),
                        Wrap(
                          spacing: 8,
                          runSpacing: 8,
                          children: [
                            FilledButton.tonalIcon(
                              onPressed: () => _command(
                                context,
                                widget.bridge,
                                'profile.avatar',
                                {'remove': false},
                              ),
                              icon: const Icon(
                                Icons.add_a_photo_outlined,
                                size: 18,
                              ),
                              label: const Text('Change photo'),
                            ),
                            TextButton(
                              style: TextButton.styleFrom(
                                foregroundColor: Theme.of(
                                  context,
                                ).colorScheme.onPrimaryContainer,
                              ),
                              onPressed: () => _command(
                                context,
                                widget.bridge,
                                'profile.avatar',
                                {'remove': true},
                              ),
                              child: const Text('Remove'),
                            ),
                          ],
                        ),
                      ] else if (widget.jid != null) ...[
                        const SizedBox(height: 18),
                        AnimatedBuilder(
                          animation: widget.bridge,
                          builder: (context, _) {
                            final blocked =
                                (widget.bridge.home['blockedJids'] as List? ??
                                        const [])
                                    .contains(widget.jid);
                            return FilledButton.tonalIcon(
                              onPressed: () => _command(
                                context,
                                widget.bridge,
                                blocked ? 'blocking.unblock' : 'blocking.block',
                                {'jid': widget.jid},
                              ),
                              icon: Icon(
                                blocked
                                    ? Icons.lock_open_outlined
                                    : Icons.block_outlined,
                                size: 18,
                              ),
                              label: Text(
                                blocked ? 'Unblock user' : 'Block user',
                              ),
                            );
                          },
                        ),
                      ],
                    ],
                  ),
                ),
                const SizedBox(height: 30),
                WaddleSectionHeading(
                  title: _self ? 'Introduce yourself' : 'About',
                  eyebrow: 'THE DETAILS',
                ),
                const SizedBox(height: 18),
                for (final spec in const [
                  ('fullName', 'Full name', 160),
                  ('nickname', 'Nickname', 80),
                  ('pronouns', 'Pronouns', 48),
                  ('note', 'About you', 500),
                  ('url', 'Website', 240),
                ])
                  Padding(
                    padding: const EdgeInsets.only(bottom: 16),
                    child: TextFormField(
                      controller: _fields[spec.$1],
                      readOnly: !_self || spec.$1 == 'fullName',
                      maxLength: spec.$3,
                      maxLines: spec.$1 == 'note' ? 3 : 1,
                      keyboardType: spec.$1 == 'url'
                          ? TextInputType.url
                          : TextInputType.text,
                      decoration: InputDecoration(
                        labelText: spec.$2,
                        helperText: _self && spec.$1 == 'fullName'
                            ? 'Managed by your sign-in provider'
                            : null,
                        border: OutlineInputBorder(
                          borderRadius: BorderRadius.circular(18),
                        ),
                        counterText: '',
                      ),
                      validator: (value) {
                        if (spec.$1 != 'url' ||
                            value == null ||
                            value.trim().isEmpty) {
                          return null;
                        }
                        final url = Uri.tryParse(value.trim());
                        return url != null &&
                                url.hasAuthority &&
                                ['https', 'http'].contains(url.scheme)
                            ? null
                            : 'Enter a complete website address.';
                      },
                    ),
                  ),
                if (_self) ...[
                  const SizedBox(height: 12),
                  WaddleSectionHeading(
                    title: 'In your world',
                    eyebrow: 'A LITTLE UPDATE',
                  ),
                  const SizedBox(height: 14),
                  _StatusEditor(
                    bridge: widget.bridge,
                    kind: 'mood',
                    title: 'Mood',
                    icon: Icons.mood_outlined,
                    values: _map(_profile['mood']),
                    fields: const {'kind': 'Mood', 'text': 'Status message'},
                  ),
                  _StatusEditor(
                    bridge: widget.bridge,
                    kind: 'activity',
                    title: 'Activity',
                    icon: Icons.directions_walk_outlined,
                    values: _map(_profile['activity']),
                    fields: const {
                      'general': 'Activity',
                      'specific': 'Specific activity',
                      'text': 'Status message',
                    },
                  ),
                  _StatusEditor(
                    bridge: widget.bridge,
                    kind: 'tune',
                    title: 'Listening to',
                    icon: Icons.music_note_outlined,
                    values: _map(_profile['tune']),
                    fields: const {
                      'artist': 'Artist',
                      'title': 'Title',
                      'source': 'Album',
                      'track': 'Track',
                      'lengthSeconds': 'Length (seconds)',
                      'rating': 'Rating (1–10)',
                      'uri': 'Link',
                    },
                  ),
                ],
              ],
            ),
          ),
  );
}

class _StatusEditor extends StatefulWidget {
  const _StatusEditor({
    required this.bridge,
    required this.kind,
    required this.title,
    required this.icon,
    required this.fields,
    required this.values,
  });
  final WaddleBridge bridge;
  final String kind, title;
  final IconData icon;
  final Map<String, String> fields;
  final Map<String, dynamic> values;
  @override
  State<_StatusEditor> createState() => _StatusEditorState();
}

class _StatusEditorState extends State<_StatusEditor> {
  late final _controllers = {
    for (final key in widget.fields.keys)
      key: TextEditingController(text: _text(widget.values[key])),
  };
  bool _busy = false;
  @override
  void dispose() {
    for (final controller in _controllers.values) {
      controller.dispose();
    }
    super.dispose();
  }

  Future<void> _submit(bool clear) async {
    final args = <String, dynamic>{'clear': clear};
    if (!clear) {
      for (final entry in _controllers.entries) {
        final text = entry.value.text.trim();
        if (['lengthSeconds', 'rating'].contains(entry.key)) {
          final number = int.tryParse(text);
          if (text.isNotEmpty &&
              (number == null ||
                  number < 1 ||
                  number > 2147483647 ||
                  (entry.key == 'rating' && (number < 1 || number > 10)))) {
            ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(
                content: Text(
                  entry.key == 'rating'
                      ? 'Choose a rating from 1 to 10.'
                      : 'Enter a valid length.',
                ),
              ),
            );
            return;
          }
          args[entry.key] = number;
        } else {
          args[entry.key] = text;
        }
      }
      if (widget.kind == 'mood' && _text(args['kind']).isEmpty ||
          widget.kind == 'activity' && _text(args['general']).isEmpty ||
          widget.kind == 'tune' &&
              _controllers.values.every((field) => field.text.trim().isEmpty)) {
        ScaffoldMessenger.of(context).showSnackBar(
          const SnackBar(content: Text('Add a status before publishing.')),
        );
        return;
      }
    }
    setState(() => _busy = true);
    try {
      await widget.bridge.invoke('profile.${widget.kind}', args);
      if (!mounted) {
        return;
      }
      if (clear) {
        for (final controller in _controllers.values) {
          controller.clear();
        }
      }
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text(clear ? 'Status cleared' : 'Status published')),
      );
    } catch (error) {
      if (mounted) {
        ScaffoldMessenger.of(
          context,
        ).showSnackBar(SnackBar(content: Text(error.toString())));
      }
    } finally {
      if (mounted) {
        setState(() => _busy = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.only(bottom: 12),
    child: WaddlePanel(
      padding: EdgeInsets.zero,
      child: ExpansionTile(
        leading: _SettingIcon(widget.icon),
        title: Text(widget.title),
        childrenPadding: const EdgeInsets.fromLTRB(16, 0, 16, 16),
        children: [
          for (final entry in widget.fields.entries)
            Padding(
              padding: const EdgeInsets.only(bottom: 12),
              child: entry.key == 'kind' || entry.key == 'general'
                  ? DropdownButtonFormField<String>(
                      initialValue: _controllers[entry.key]!.text.isEmpty
                          ? null
                          : _controllers[entry.key]!.text,
                      isExpanded: true,
                      menuMaxHeight: 360,
                      decoration: InputDecoration(
                        labelText: entry.value,
                        border: OutlineInputBorder(
                          borderRadius: BorderRadius.circular(18),
                        ),
                      ),
                      items: (entry.key == 'kind' ? moodKinds : generalActivities)
                          .map(
                            (value) => DropdownMenuItem(
                              value: value,
                              child: Text(
                                value
                                    .split('_')
                                    .map(
                                      (word) =>
                                          '${word[0].toUpperCase()}${word.substring(1)}',
                                    )
                                    .join(' '),
                              ),
                            ),
                          )
                          .toList(),
                      onChanged: _busy
                          ? null
                          : (value) => setState(
                              () => _controllers[entry.key]!.text = value ?? '',
                            ),
                    )
                  : TextField(
                      controller: _controllers[entry.key],
                      keyboardType:
                          ['lengthSeconds', 'rating'].contains(entry.key)
                          ? TextInputType.number
                          : TextInputType.text,
                      decoration: InputDecoration(
                        labelText: entry.value,
                        border: OutlineInputBorder(
                          borderRadius: BorderRadius.circular(18),
                        ),
                      ),
                    ),
            ),
          Wrap(
            alignment: WrapAlignment.end,
            runSpacing: 8,
            children: [
              TextButton(
                onPressed: _busy ? null : () => _submit(true),
                child: const Text('Clear'),
              ),
              const SizedBox(width: 8),
              FilledButton.tonal(
                onPressed: _busy ? null : () => _submit(false),
                child: Text(_busy ? 'Publishing…' : 'Publish'),
              ),
            ],
          ),
        ],
      ),
    ),
  );
}

class PeopleScreen extends StatefulWidget {
  const PeopleScreen({
    super.key,
    required this.bridge,
    required this.onMessage,
    this.onGroup,
  });
  final WaddleBridge bridge;
  final void Function(String jid, String name) onMessage;
  final void Function(String jid, String name)? onGroup;
  @override
  State<PeopleScreen> createState() => _PeopleScreenState();
}

class _PeopleScreenState extends State<PeopleScreen> {
  final _search = TextEditingController();
  final _selection = <String>{};
  Timer? _timer;
  List<Map<String, dynamic>> _results = [];
  bool _loading = false, _groupMode = false, _creating = false;
  int _ticket = 0;
  String? _error;
  @override
  void dispose() {
    _ticket++;
    _timer?.cancel();
    _search.dispose();
    super.dispose();
  }

  void _changed(String query) {
    _timer?.cancel();
    final ticket = ++_ticket;
    if (query.trim().isEmpty) {
      setState(() {
        _loading = false;
        _results = [];
        _error = null;
      });
      return;
    }
    setState(() {
      _loading = true;
      _error = null;
    });
    _timer = Timer(const Duration(milliseconds: 250), () async {
      try {
        final result = await widget.bridge.invoke('directory.search', {
          'query': query.trim(),
        });
        if (!mounted || ticket != _ticket) {
          return;
        }
        setState(() {
          _results = _rows(result is List ? result : _map(result)['users']);
          _loading = false;
        });
      } catch (error) {
        if (mounted && ticket == _ticket) {
          setState(() {
            _error = error.toString();
            _loading = false;
          });
        }
      }
    });
  }

  Future<void> _createGroup() async {
    final name = await showDialog<String>(
      context: context,
      builder: (_) => const _GroupNameDialog(),
    );
    if (name == null || !mounted) {
      return;
    }
    setState(() => _creating = true);
    try {
      final result = _map(
        await widget.bridge.invoke('group.create', {
          'name': name,
          'members': _selection.toList(),
        }),
      );
      if (!mounted) {
        return;
      }
      final jid = _text(result['jid'] ?? result['roomJid']);
      if (jid.isNotEmpty) {
        Navigator.pop(context);
        (widget.onGroup ?? widget.onMessage)(
          jid,
          name.isEmpty ? 'Group message' : name,
        );
      }
    } catch (error) {
      if (mounted) {
        ScaffoldMessenger.of(
          context,
        ).showSnackBar(SnackBar(content: Text(error.toString())));
      }
    } finally {
      if (mounted) {
        setState(() => _creating = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: widget.bridge,
    builder: (context, _) {
      final people = _search.text.trim().isEmpty
          ? _rows(widget.bridge.home['people'])
          : _results;
      return Scaffold(
        appBar: AppBar(
          title: const WaddleBrand(compact: true),
          actions: [
            if (!_groupMode)
              IconButton(
                tooltip: 'New group message',
                icon: const Icon(Icons.group_add_outlined),
                onPressed: () => setState(() => _groupMode = true),
              ),
          ],
        ),
        floatingActionButton: _groupMode
            ? FloatingActionButton.extended(
                onPressed: _selection.isEmpty || _creating
                    ? null
                    : _createGroup,
                icon: _creating
                    ? const SizedBox.square(
                        dimension: 20,
                        child: CircularProgressIndicator(strokeWidth: 2),
                      )
                    : const Icon(Icons.arrow_forward_rounded),
                label: Text('Create · ${_selection.length}'),
              )
            : null,
        body: Column(
          children: [
            _PageIntro(
              _groupMode ? 'Bring people\ntogether.' : 'Good company.',
              _groupMode
                  ? 'Choose the people for your next conversation.'
                  : 'Find a familiar face. Start something new.',
              eyebrow: _groupMode ? 'New group message' : 'The directory',
            ),
            Padding(
              padding: const EdgeInsets.fromLTRB(20, 0, 20, 20),
              child: SearchBar(
                controller: _search,
                hintText: 'Find someone',
                leading: const Icon(Icons.search_rounded),
                onChanged: _changed,
                trailing: [
                  if (_search.text.isNotEmpty)
                    IconButton(
                      tooltip: 'Clear search',
                      onPressed: () {
                        _search.clear();
                        _changed('');
                      },
                      icon: const Icon(Icons.close_rounded),
                    ),
                ],
              ),
            ),
            if (_loading) const LinearProgressIndicator(),
            if (_error != null)
              MaterialBanner(
                content: const Text('Could not search the directory.'),
                actions: [
                  TextButton(
                    onPressed: () => _changed(_search.text),
                    child: const Text('Retry'),
                  ),
                ],
              ),
            Expanded(
              child: people.isEmpty && !_loading
                  ? _Empty(
                      Icons.people_outline_rounded,
                      _search.text.isEmpty
                          ? 'Your community'
                          : 'No people found',
                      _search.text.isEmpty
                          ? 'Search the directory to start a conversation.'
                          : 'Try another name or address.',
                    )
                  : ListView.builder(
                      padding: const EdgeInsets.only(bottom: 100),
                      itemCount: people.length,
                      itemBuilder: (context, index) {
                        final person = people[index];
                        final jid = _text(person['jid'] ?? person['bareJid']);
                        final ownJid = widget.bridge.session['jid'] as String?;
                        final remoteHost =
                            DisplayNameResolver.isRemoteJid(jid, ownJid)
                            ? DisplayNameResolver.hostOf(jid)
                            : null;
                        final name = _text(
                          person['name'] ??
                              person['displayName'] ??
                              person['username'],
                          jid,
                        );
                        final rawActivity = person['activity'];
                        final activityLabel = switch (rawActivity) {
                          Map() => _text(
                            rawActivity['text'],
                            _text(
                              rawActivity['specific'] ?? rawActivity['general'],
                            ).replaceAll('_', ' '),
                          ),
                          String() => rawActivity.trim(),
                          _ => '',
                        };
                        final showLabel = _text(person['show']);
                        final detailText = person['inHuddle'] == true
                            ? 'In a call'
                            : activityLabel.isNotEmpty
                            ? (showLabel.isNotEmpty
                                  ? '$showLabel · $activityLabel'
                                  : activityLabel)
                            : _text(person['show'], jid);
                        return _DirectoryRow(
                          bridge: widget.bridge,
                          jid: jid,
                          name: name,
                          remoteHost: remoteHost,
                          detail: detailText,
                          online: [
                            'available',
                            'chat',
                          ].contains(person['show']),
                          trailing: _groupMode
                              ? Checkbox(
                                  value: _selection.contains(jid),
                                  onChanged: (_) => setState(() {
                                    if (!_selection.add(jid)) {
                                      _selection.remove(jid);
                                    }
                                  }),
                                )
                              : Icon(
                                  Icons.arrow_outward_rounded,
                                  size: 20,
                                  color: Theme.of(context).colorScheme.primary,
                                ),
                          onTap: () {
                            if (_groupMode) {
                              setState(() {
                                if (!_selection.add(jid)) {
                                  _selection.remove(jid);
                                }
                              });
                            } else {
                              Navigator.pop(context);
                              widget.onMessage(jid, name);
                            }
                          },
                        );
                      },
                    ),
            ),
          ],
        ),
      );
    },
  );
}

class _GroupNameDialog extends StatefulWidget {
  const _GroupNameDialog();

  @override
  State<_GroupNameDialog> createState() => _GroupNameDialogState();
}

class _GroupNameDialogState extends State<_GroupNameDialog> {
  final _name = TextEditingController();

  @override
  void dispose() {
    _name.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => AlertDialog(
    title: const Text('New group message'),
    content: TextField(
      controller: _name,
      autofocus: true,
      maxLength: 80,
      decoration: const InputDecoration(labelText: 'Group name (optional)'),
    ),
    actions: [
      TextButton(
        onPressed: () => Navigator.pop(context),
        child: const Text('Cancel'),
      ),
      FilledButton(
        onPressed: () => Navigator.pop(context, _name.text.trim()),
        child: const Text('Create'),
      ),
    ],
  );
}

class ActivityScreen extends StatelessWidget {
  const ActivityScreen({
    super.key,
    required this.bridge,
    required this.onOpen,
    this.embedded = true,
  });
  final WaddleBridge bridge;
  final void Function(String jid, String title, bool group, {String? threadId})
  onOpen;
  final bool embedded;
  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: bridge,
    builder: (context, _) {
      final activity = bridge.topic('activity');
      final mentions = _rows(activity['mentions']);
      final inbox = _rows(activity['entries']);
      final unread = [
        ..._rows(bridge.home['rooms'])
            .where((row) => (row['unread'] as num? ?? 0) > 0)
            .map((row) => {...row, 'group': true}),
        ..._rows(
          bridge.home['dmPeers'],
        ).where((row) => (row['unread'] as num? ?? 0) > 0),
      ];
      final rows = inbox.isEmpty ? unread : inbox;
      return Scaffold(
        appBar: embedded ? null : AppBar(title: const Text('Activity')),
        body: rows.isEmpty && mentions.isEmpty
            ? const _Empty(
                Icons.mark_chat_read_outlined,
                'All caught up',
                'New messages and mentions will appear here.',
              )
            : ListView(
                padding: const EdgeInsets.only(bottom: 24),
                children: [
                  if (mentions.isNotEmpty)
                    _Section(
                      'Mentions',
                      mentions
                          .map(
                            (row) => ListTile(
                              leading: const CircleAvatar(
                                child: Icon(Icons.alternate_email_rounded),
                              ),
                              title: Text(
                                _text(row['author'] ?? row['name'], 'Mention'),
                              ),
                              subtitle: Text(
                                _text(row['body']),
                                maxLines: 2,
                                overflow: TextOverflow.ellipsis,
                              ),
                              onTap: () => onOpen(
                                _text(row['jid'] ?? row['conversationJid']),
                                _text(row['title'] ?? row['name']),
                                row['group'] != false,
                                threadId: row['threadId'] as String?,
                              ),
                            ),
                          )
                          .toList(),
                    ),
                  if (rows.isNotEmpty)
                    _Section(
                      'Unread conversations',
                      rows.map((row) {
                        final jid = _text(row['jid'] ?? row['conversationJid']);
                        final name = _text(row['name'] ?? row['title'], jid);
                        return ListTile(
                          leading: row['threadId'] == null
                              ? PersonAvatar(name: name)
                              : const CircleAvatar(
                                  child: Icon(Icons.forum_outlined),
                                ),
                          title: Text(
                            row['threadId'] == null ? name : 'Thread in $name',
                          ),
                          subtitle: row['body'] == null
                              ? null
                              : Text(
                                  _text(row['body']),
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                ),
                          trailing: Badge.count(
                            count: (row['unread'] as num? ?? 1).toInt(),
                          ),
                          onTap: () => onOpen(
                            jid,
                            name,
                            row['group'] == true ||
                                row['groupDm'] == true ||
                                jid.contains('@muc.'),
                            threadId: row['threadId'] as String?,
                          ),
                        );
                      }).toList(),
                    ),
                ],
              ),
      );
    },
  );
}

class ActiveCallScreen extends StatefulWidget {
  const ActiveCallScreen({super.key, required this.bridge});
  final WaddleBridge bridge;
  @override
  State<ActiveCallScreen> createState() => _ActiveCallScreenState();
}

class _ActiveCallScreenState extends State<ActiveCallScreen> {
  late final Timer _timer;
  DateTime? _activeSince;
  WaddleBridge get bridge => widget.bridge;
  Future<void> _pickDevice(String sid) async {
    final available = await _command(context, widget.bridge, 'call.devices', {
      'expectedSid': sid,
    });
    if (!mounted || available == null || widget.bridge.call['sid'] != sid) {
      return;
    }
    final devices = _rows(available);
    final choice = await showModalBottomSheet<Map<String, dynamic>>(
      context: context,
      showDragHandle: true,
      builder: (context) => SafeArea(
        child: ListView(
          shrinkWrap: true,
          children: [
            if (devices.isEmpty)
              const ListTile(title: Text('No media devices available')),
            for (final group in const {
              'audioinput': 'Microphone',
              'audiooutput': 'Audio output',
              'videoinput': 'Camera',
            }.entries)
              if (devices.any((device) => device['kind'] == group.key)) ...[
                ListTile(
                  title: Text(
                    group.value,
                    style: Theme.of(context).textTheme.titleSmall,
                  ),
                ),
                for (final device
                    in devices
                        .where((device) => device['kind'] == group.key)
                        .indexed)
                  ListTile(
                    title: Text(
                      _text(device.$2['label']).isEmpty
                          ? '${group.value} ${device.$1 + 1}'
                          : _text(device.$2['label']),
                    ),
                    trailing: device.$2['selected'] == true
                        ? const Icon(Icons.check)
                        : null,
                    onTap: () => Navigator.pop(context, device.$2),
                  ),
              ],
          ],
        ),
      ),
    );
    if (choice == null || !mounted) return;
    await _command(context, widget.bridge, 'call.selectDevice', {
      'expectedSid': sid,
      'kind': choice['kind'],
      'id': choice['id'],
    });
  }

  @override
  void initState() {
    super.initState();
    _trackCall();
    bridge.addListener(_trackCall);
    _timer = Timer.periodic(const Duration(seconds: 1), (_) {
      if (mounted && _activeSince != null) {
        setState(() {});
      }
    });
  }

  void _trackCall() {
    if (bridge.call['state'] == 'active') {
      _activeSince ??= DateTime.now();
    } else {
      _activeSince = null;
    }
  }

  @override
  void dispose() {
    bridge.removeListener(_trackCall);
    _timer.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: bridge,
    builder: (context, _) {
      final call = bridge.call;
      final sid = _text(call['sid']);
      final state = _text(call['state'], 'idle');
      if (call['compact'] == true) return const SizedBox.shrink();
      final incoming = state == 'incoming';
      final ended = state == 'ended' || state == 'idle';
      final address = _text(call['peer'] ?? call['peerJid']);
      final name = _text(
        call['peerName'],
        address.isEmpty ? 'Call' : address.split('@').first,
      );
      final roster = _rows(call['participants'] ?? call['roster']);
      final video = call['video'] == true;
      final seconds =
          (call['durationSeconds'] as num?)?.toInt() ??
          (_activeSince == null
              ? 0
              : DateTime.now().difference(_activeSince!).inSeconds);
      final subtitle = switch (state) {
        'incoming' => video ? 'Incoming video call' : 'Incoming voice call',
        'outgoing' => 'Calling…',
        'connecting' => 'Connecting…',
        'active' =>
          '${seconds ~/ 60}:${(seconds % 60).toString().padLeft(2, '0')}',
        'ended' => 'Call ended',
        _ => 'Connecting…',
      };
      final colors = Theme.of(context).colorScheme;
      final showVideo =
          (video ||
              call['cameraEnabled'] == true ||
              call['remoteCamera'] == true ||
              call['screenShareEnabled'] == true ||
              call['remoteScreenShare'] == true) &&
          !incoming &&
          !ended;
      Widget control(
        String label,
        IconData icon,
        String command, {
        bool selected = false,
        VoidCallback? action,
        bool enabled = true,
      }) => SizedBox(
        width: 84,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            IconButton.filledTonal(
              style: IconButton.styleFrom(
                minimumSize: const Size(60, 60),
                backgroundColor: selected
                    ? colors.primary
                    : colors.surfaceContainer,
                foregroundColor: selected ? colors.onPrimary : colors.onSurface,
                shape: RoundedRectangleBorder(
                  borderRadius: BorderRadius.circular(20),
                ),
              ),
              isSelected: selected,
              onPressed: !enabled
                  ? null
                  : action ??
                        () => _command(context, bridge, 'call.$command', {
                          'expectedSid': sid,
                        }),
              icon: Icon(icon),
              tooltip: label,
              iconSize: 25,
            ),
            const SizedBox(height: 10),
            Text(
              label,
              textAlign: TextAlign.center,
              style: Theme.of(context).textTheme.labelMedium,
            ),
          ],
        ),
      );
      final screen = Scaffold(
        appBar: AppBar(title: const WaddleBrand(compact: true)),
        body: SafeArea(
          child: LayoutBuilder(
            builder: (context, constraints) => SingleChildScrollView(
              padding: const EdgeInsets.fromLTRB(20, 12, 20, 28),
              child: Center(
                child: ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 560),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      Row(
                        children: [
                          Expanded(
                            child: Text(
                              call['group'] == true
                                  ? 'TOGETHER, IN REAL TIME'
                                  : 'A LITTLE CLOSER',
                              style: Theme.of(context).textTheme.labelSmall
                                  ?.copyWith(
                                    letterSpacing: 1.5,
                                    fontWeight: FontWeight.w800,
                                    color: colors.primary,
                                  ),
                            ),
                          ),
                          Icon(
                            video
                                ? Icons.videocam_outlined
                                : Icons.graphic_eq_rounded,
                            color: colors.primary,
                            size: 24,
                          ),
                        ],
                      ),
                      const SizedBox(height: 20),
                      if (showVideo)
                        AspectRatio(
                          aspectRatio: 4 / 5,
                          child: ClipRRect(
                            borderRadius: BorderRadius.circular(28),
                            child: bridge.callVideo(context),
                          ),
                        )
                      else
                        WaddlePanel(
                          color: colors.primaryContainer,
                          child: Padding(
                            padding: const EdgeInsets.symmetric(vertical: 24),
                            child: Column(
                              children: [
                                SizedBox(
                                  height: 152,
                                  child: Stack(
                                    alignment: Alignment.center,
                                    children: [
                                      Positioned.fill(
                                        child: WaddleMotif(
                                          color: colors.onPrimaryContainer
                                              .withValues(alpha: .12),
                                        ),
                                      ),
                                      WaddleAvatar(name: name, size: 104),
                                    ],
                                  ),
                                ),
                                const SizedBox(height: 16),
                                Text(
                                  name,
                                  textAlign: TextAlign.center,
                                  style: Theme.of(context)
                                      .textTheme
                                      .headlineLarge
                                      ?.copyWith(
                                        fontWeight: FontWeight.w800,
                                        letterSpacing: -1.1,
                                        color: colors.onPrimaryContainer,
                                      ),
                                ),
                                const SizedBox(height: 14),
                                Text(
                                  subtitle,
                                  textAlign: TextAlign.center,
                                  style: Theme.of(context).textTheme.titleMedium
                                      ?.copyWith(
                                        color: colors.onPrimaryContainer,
                                        fontFeatures: const [
                                          FontFeature.tabularFigures(),
                                        ],
                                      ),
                                ),
                              ],
                            ),
                          ),
                        ),
                      if (showVideo) ...[
                        const SizedBox(height: 20),
                        Text(
                          name,
                          style: Theme.of(context).textTheme.headlineMedium
                              ?.copyWith(fontWeight: FontWeight.w800),
                        ),
                        const SizedBox(height: 8),
                        Text(
                          subtitle,
                          style: Theme.of(context).textTheme.bodyLarge
                              ?.copyWith(color: colors.onSurfaceVariant),
                        ),
                      ],
                      if (_rows(call['reactions']).isNotEmpty)
                        Semantics(
                          liveRegion: true,
                          child: Wrap(
                            spacing: 8,
                            children: [
                              for (final reaction in _rows(call['reactions']))
                                Tooltip(
                                  message: _text(reaction['from']),
                                  child: Text(
                                    _text(reaction['emoji']),
                                    style: const TextStyle(fontSize: 28),
                                  ),
                                ),
                            ],
                          ),
                        ),
                      if (call['error'] != null)
                        Padding(
                          padding: const EdgeInsets.only(top: 18),
                          child: Text(
                            _text(call['error']),
                            style: TextStyle(color: colors.error),
                          ),
                        ),
                      if (call['mediaIssue'] case final Map issue) ...[
                        const SizedBox(height: 16),
                        Card.outlined(
                          key: const ValueKey('call-media-issue-banner'),
                          child: Padding(
                            padding: const EdgeInsets.all(14),
                            child: Column(
                              crossAxisAlignment: CrossAxisAlignment.start,
                              mainAxisSize: MainAxisSize.min,
                              children: [
                                Row(
                                  children: [
                                    Icon(
                                      Icons.warning_amber_rounded,
                                      color: colors.error,
                                    ),
                                    const SizedBox(width: 8),
                                    Expanded(
                                      child: Text(
                                        _text(
                                          issue['message'],
                                          'Call media encountered an issue.',
                                        ),
                                      ),
                                    ),
                                  ],
                                ),
                                const SizedBox(height: 8),
                                Wrap(
                                  spacing: 8,
                                  children: [
                                    if (issue['canRetry'] == true)
                                      FilledButton.tonal(
                                        onPressed: () => _command(
                                          context,
                                          bridge,
                                          'call.retryMedia',
                                          {'expectedSid': sid},
                                        ),
                                        child: const Text('Retry'),
                                      ),
                                    TextButton(
                                      onPressed: () => _command(
                                        context,
                                        bridge,
                                        'call.dismissMediaIssue',
                                        {'expectedSid': sid},
                                      ),
                                      child: const Text('Dismiss'),
                                    ),
                                  ],
                                ),
                              ],
                            ),
                          ),
                        ),
                      ],
                      if (roster.isNotEmpty) ...[
                        const SizedBox(height: 26),
                        WaddleSectionHeading(title: 'With you'),
                        const SizedBox(height: 14),
                        WaddlePanel(
                          child: Wrap(
                            spacing: 20,
                            runSpacing: 20,
                            children: roster
                                .map(
                                  (person) => SizedBox(
                                    width: 88,
                                    child: Column(
                                      children: [
                                        Badge(
                                          isLabelVisible:
                                              person['handRaised'] == true,
                                          label: const Icon(
                                            Icons.back_hand_rounded,
                                            size: 12,
                                          ),
                                          child: WaddleAvatar(
                                            name: _text(
                                              person['name'] ?? person['nick'],
                                              '?',
                                            ),
                                            size: 44,
                                          ),
                                        ),
                                        const SizedBox(height: 8),
                                        Text(
                                          _text(
                                            person['name'] ?? person['nick'],
                                          ),
                                          textAlign: TextAlign.center,
                                          style: Theme.of(
                                            context,
                                          ).textTheme.labelMedium,
                                        ),
                                      ],
                                    ),
                                  ),
                                )
                                .toList(),
                          ),
                        ),
                      ],
                      const SizedBox(height: 24),
                      if (incoming)
                        WaddlePanel(
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.stretch,
                            children: [
                              FilledButton.icon(
                                onPressed: () => _command(
                                  context,
                                  bridge,
                                  'call.accept',
                                  {'expectedSid': sid},
                                ),
                                icon: Icon(
                                  video
                                      ? Icons.videocam_rounded
                                      : Icons.call_rounded,
                                ),
                                label: const Text('Answer call'),
                              ),
                              const SizedBox(height: 10),
                              OutlinedButton.icon(
                                onPressed: () => _command(
                                  context,
                                  bridge,
                                  'call.decline',
                                  {'expectedSid': sid},
                                ),
                                icon: Icon(
                                  Icons.call_end_rounded,
                                  color: colors.error,
                                ),
                                label: const Text('Decline'),
                              ),
                            ],
                          ),
                        )
                      else if (ended)
                        FilledButton(
                          onPressed: () async {
                            await _command(context, bridge, 'call.dismiss', {
                              'expectedSid': sid,
                            });
                            if (context.mounted) Navigator.maybePop(context);
                          },
                          child: const Text('Done'),
                        )
                      else ...[
                        WaddlePanel(
                          padding: const EdgeInsets.symmetric(
                            horizontal: 12,
                            vertical: 20,
                          ),
                          child: Wrap(
                            spacing: 10,
                            runSpacing: 20,
                            alignment: WrapAlignment.center,
                            children: [
                              control(
                                call['microphoneEnabled'] == false
                                    ? 'Unmute'
                                    : 'Mute',
                                call['microphoneEnabled'] == false
                                    ? Icons.mic_off_rounded
                                    : Icons.mic_rounded,
                                'microphone',
                                selected: call['microphoneEnabled'] == false,
                              ),
                              if (call['speakerSupported'] != false)
                                control(
                                  'Speaker',
                                  Icons.volume_up_rounded,
                                  'speaker',
                                  selected: call['speakerEnabled'] == true,
                                ),
                              if (video)
                                control(
                                  'Camera',
                                  call['cameraEnabled'] == false
                                      ? Icons.videocam_off_rounded
                                      : Icons.videocam_rounded,
                                  'camera',
                                  selected: call['cameraEnabled'] != false,
                                ),
                              if (video)
                                control(
                                  'Flip camera',
                                  Icons.cameraswitch_rounded,
                                  'flipCamera',
                                ),
                              if (state == 'active') ...[
                                control(
                                  'Devices',
                                  Icons.tune,
                                  'devices',
                                  action: () => _pickDevice(sid),
                                ),
                                control(
                                  'Call settings',
                                  Icons.monitor_heart_outlined,
                                  'quality',
                                  action: () =>
                                      showCallQuality(context, bridge, sid),
                                ),
                                control(
                                  'React',
                                  Icons.add_reaction_outlined,
                                  'react',
                                  action: () async {
                                    final emoji =
                                        await showModalBottomSheet<String>(
                                          context: context,
                                          showDragHandle: true,
                                          builder: (sheet) => SafeArea(
                                            child: Wrap(
                                              alignment: WrapAlignment.center,
                                              children: [
                                                for (final symbol in const [
                                                  '👍',
                                                  '❤️',
                                                  '🎉',
                                                  '😂',
                                                  '👏',
                                                  '👋',
                                                ])
                                                  TextButton(
                                                    onPressed: () =>
                                                        Navigator.pop(
                                                          sheet,
                                                          symbol,
                                                        ),
                                                    child: Text(
                                                      symbol,
                                                      style: const TextStyle(
                                                        fontSize: 30,
                                                      ),
                                                    ),
                                                  ),
                                              ],
                                            ),
                                          ),
                                        );
                                    if (emoji != null && context.mounted) {
                                      await _command(
                                        context,
                                        bridge,
                                        'call.react',
                                        {'expectedSid': sid, 'emoji': emoji},
                                      );
                                    }
                                  },
                                ),
                                if (_rows(call['audioTracks']).isNotEmpty)
                                  control(
                                    'Volume mixer',
                                    Icons.graphic_eq,
                                    'volume',
                                    action: () =>
                                        _showCallMixer(context, bridge, sid),
                                  ),
                                if (showVideo)
                                  control(
                                    'Full screen',
                                    Icons.fullscreen,
                                    'fullScreen',
                                    action: () =>
                                        _showFullCall(context, bridge, sid),
                                  ),
                                if (call['compactSupported'] == true)
                                  control(
                                    'Compact window',
                                    Icons.picture_in_picture_alt,
                                    'compact',
                                    action: () => _command(
                                      context,
                                      bridge,
                                      'call.compact',
                                      {'expectedSid': sid, 'enabled': true},
                                    ),
                                  ),
                                if (call['cameraBackgroundSupported'] == true)
                                  control(
                                    'Background',
                                    Icons.portrait_outlined,
                                    'background',
                                    action: () => _pickCallBackground(
                                      context,
                                      bridge,
                                      sid,
                                    ),
                                  ),
                                if (call['screenShareSupported'] == true)
                                  control(
                                    call['screenShareEnabled'] == true
                                        ? 'Stop sharing'
                                        : 'Share screen',
                                    Icons.screen_share_outlined,
                                    'screenShare',
                                    selected:
                                        call['screenShareEnabled'] == true,
                                    enabled: call['screenShareBusy'] != true,
                                  ),
                              ],
                              if (call['group'] == true)
                                control(
                                  call['handRaised'] == true
                                      ? 'Lower hand'
                                      : 'Raise hand',
                                  Icons.back_hand_outlined,
                                  'hand',
                                  selected: call['handRaised'] == true,
                                ),
                            ],
                          ),
                        ),
                        const SizedBox(height: 16),
                        FilledButton.icon(
                          style: FilledButton.styleFrom(
                            backgroundColor: colors.error,
                            foregroundColor: colors.onError,
                            minimumSize: const Size(160, 56),
                          ),
                          onPressed: () => _command(
                            context,
                            bridge,
                            'call.hangup',
                            {'expectedSid': sid},
                          ),
                          icon: const Icon(Icons.call_end_rounded),
                          label: const Text('End call'),
                        ),
                      ],
                    ],
                  ),
                ),
              ),
            ),
          ),
        ),
      );
      return _CallShortcuts(
        bridge: bridge,
        sid: sid,
        active: state == 'active',
        child: screen,
      );
    },
  );
}
