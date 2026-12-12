part of '../app.dart';

const _sidebarBreakpoint = 768.0;
typedef _OpenEntry = void Function(Map<String, dynamic> row, bool group);
typedef _Destination = ({String route, String label, IconData icon});
const List<_Destination> _views = [
  (route: '/', label: 'Home', icon: Icons.home_outlined),
  (route: 'inbox', label: 'Inbox', icon: Icons.inbox_outlined),
  (route: 'events', label: 'Calendar', icon: Icons.calendar_today_outlined),
  (route: 'people', label: 'People', icon: Icons.people_outline),
];
const List<_Destination> _more = [
  (route: 'threads', label: 'Discussions', icon: Icons.forum_outlined),
  (route: 'feed', label: 'Feed', icon: Icons.article_outlined),
  (route: 'stories', label: 'Stories', icon: Icons.photo_library_outlined),
  (route: 'trips', label: 'Trips', icon: Icons.map_outlined),
  (route: 'remote', label: 'Remote communities', icon: Icons.public),
];
String _entryName(Map row) =>
    (row['name'] as String?) ?? '${row['jid'] ?? ''}'.split('@').first;
int _count(Map row, String key) => (row[key] as num?)?.toInt() ?? 0;
bool _around(Map row) =>
    const {'available', 'chat', 'online', 'dnd'}.contains(row['show']);
bool _hasCall(WaddleBridge bridge) => const {
  'incoming',
  'outgoing',
  'connecting',
  'active',
}.contains(bridge.call['state']);
String _presence(Map row) => switch (row['show']) {
  'available' || 'online' || 'chat' => 'Online',
  'away' || 'xa' => 'Away',
  'dnd' => 'Busy',
  _ => 'Offline',
};
IconData _roomIcon(Map row) => row['groupDm'] == true
    ? Icons.group_outlined
    : row['forum'] == true
    ? Icons.forum_outlined
    : Icons.chat_bubble_outline_rounded;

class _AccountSidebar extends StatefulWidget {
  const _AccountSidebar({
    required this.bridge,
    required this.page,
    this.jid,
    this.selectedServer,
    this.onSelectServer,
    required this.select,
    required this.open,
    required this.jump,
  });
  final WaddleBridge bridge;
  final String page;
  final String? jid;
  final String? selectedServer;
  final ValueChanged<String>? onSelectServer;
  final ValueChanged<String> select;
  final _OpenEntry open;
  final VoidCallback jump;

  @override
  State<_AccountSidebar> createState() => _AccountSidebarState();
}

class _AccountSidebarState extends State<_AccountSidebar> {
  final Set<String> _collapsedSpaces = {};
  bool _showLeftRooms = false;

  @override
  Widget build(BuildContext context) {
    final bridge = widget.bridge;
    final page = widget.page;
    final jid = widget.jid;
    final select = widget.select;
    final open = widget.open;
    final jump = widget.jump;
    final desktop = MediaQuery.sizeOf(context).width >= _sidebarBreakpoint;
    final theme = Theme.of(context);
    return Theme(
      data: desktop && theme.brightness == Brightness.light
          ? waddleTheme(waddleScheme(Brightness.dark))
          : theme,
      child: Builder(
        builder: (context) => AnimatedBuilder(
          animation: bridge,
          builder: (context, _) {
            final colors = Theme.of(context).colorScheme;
            final type = Theme.of(context).textTheme;
            final rooms = records(bridge.home['rooms']);
            final allLeftRooms = records(bridge.home['leftRooms']);
            final allSpaces = records(bridge.home['spaces']);
            final servers = records(bridge.home['servers']);
            final activeServer =
                widget.selectedServer ??
                bridge.home['homeDomain'] as String? ??
                servers.firstOrNull?['domain'] as String?;
            final selectedServerRow = activeServer == null
                ? null
                : servers.where((s) => s['domain'] == activeServer).firstOrNull;
            final currentRoom = rooms
                .where((row) => row['jid'] == jid)
                .firstOrNull;
            final community =
                currentRoom?['communityName'] ??
                selectedServerRow?['name'] ??
                bridge.home['communityName'] ??
                'Waddle';
            final peers = records(bridge.home['dmPeers']);
            final unread = [...rooms, ...peers].fold(
              0,
              (n, r) => n + _count(r, 'unread') + _count(r, 'threadUnread'),
            );
            final name =
                '${bridge.session['username'] ?? bridge.session['jid']?.toString().split('@').first ?? 'You'}';
            final together = bridge.preferences['serversView'] != 'one';
            final multi = servers.length >= 2;
            // Together lists every server; one-at-a-time scopes to the active
            // server. A single server never needs scoping.
            final scoped = multi && !together && activeServer != null;
            String? domainOf(Map r) =>
                (r['domain'] as String?) ??
                bridge.home['homeDomain'] as String?;
            bool inScope(String? domain) =>
                !scoped || domain == null || domain == activeServer;
            final roomRows = rooms
                .where((r) => r['groupDm'] != true)
                .where((r) => inScope(r['domain'] as String?))
                .toList();
            final leftRooms = allLeftRooms
                .where((r) => inScope(r['domain'] as String?))
                .toList();
            final spaces = allSpaces
                .where((s) => inScope(s['domain'] as String?))
                .toList();
            final direct = [
              ...rooms.where((r) => r['groupDm'] == true),
              ...peers,
            ];
            final nameCounts = <String, int>{};
            for (final peer in direct) {
              final key = _entryName(peer).toLowerCase();
              nameCounts[key] = (nameCounts[key] ?? 0) + 1;
            }
            Widget row(
              Map<String, dynamic> r,
              bool group, {
              bool avatar = false,
            }) => _SidebarRow(
              title: _entryName(r),
              subtitle:
                  avatar && (nameCounts[_entryName(r).toLowerCase()] ?? 0) > 1
                  ? r['jid'] as String?
                  : null,
              leading: avatar && r['groupDm'] != true
                  ? _AccountAvatar(
                      jid: r['jid'] as String,
                      name: _entryName(r),
                      size: 30,
                      online: _around(r),
                    )
                  : Icon(_roomIcon(r), size: 19),
              count: _count(r, 'unread') + _count(r, 'threadUnread'),
              selected: r['jid'] == jid,
              onTap: () => open(r, group),
            );
            List<Widget> body(BuildContext context, String? domain) {
              final dSpaces = domain == null
                  ? spaces
                  : spaces.where((s) => s['domain'] == domain).toList();
              final dRooms = domain == null
                  ? roomRows
                  : roomRows.where((r) => domainOf(r) == domain).toList();
              final assigned = <String>{
                for (final sp in dSpaces)
                  for (final rj in (sp['roomJids'] as List? ?? const [])) '$rj',
              };
              final loose = dRooms
                  .where((r) => !assigned.contains(r['jid']))
                  .toList();
              return [
                for (final space in dSpaces)
                  _spaceBlock(
                    context,
                    space,
                    dRooms
                        .where(
                          (r) => (space['roomJids'] as List? ?? const [])
                              .map((e) => '$e')
                              .contains(r['jid']),
                        )
                        .toList(),
                    row,
                  ),
                if (loose.isNotEmpty && dSpaces.isNotEmpty)
                  const _SubHeading('Other rooms'),
                for (final r in loose) row(r, true),
              ];
            }

            return Material(
              color: desktop ? colors.surfaceContainerLow : colors.surface,
              child: Column(
                children: [
                  Padding(
                    padding: const EdgeInsets.fromLTRB(16, 8, 12, 10),
                    child: Row(
                      children: [
                        Expanded(
                          child: InkWell(
                            onTap: () => select('/'),
                            borderRadius: BorderRadius.circular(8),
                            child: Padding(
                              padding: const EdgeInsets.symmetric(vertical: 6),
                              child: Row(
                                children: [
                                  Container(
                                    width: 36,
                                    height: 36,
                                    alignment: Alignment.center,
                                    decoration: BoxDecoration(
                                      color: const Color(0xfffff4e1),
                                      borderRadius: BorderRadius.circular(12),
                                    ),
                                    child: const WaddleMark(size: 27),
                                  ),
                                  const SizedBox(width: 10),
                                  Flexible(
                                    child: Text(
                                      '$community',
                                      overflow: TextOverflow.ellipsis,
                                      style: desktop
                                          ? type.titleMedium
                                          : type.titleLarge,
                                    ),
                                  ),
                                ],
                              ),
                            ),
                          ),
                        ),
                        PopupMenuButton<String>(
                          tooltip: 'Community menu',
                          icon: const Icon(Icons.keyboard_arrow_down_rounded),
                          onSelected: select,
                          itemBuilder: (_) => [
                            for (final dest in _more)
                              PopupMenuItem(
                                value: dest.route,
                                child: Row(
                                  children: [
                                    Icon(dest.icon, size: 20),
                                    const SizedBox(width: 12),
                                    Flexible(child: Text(dest.label)),
                                  ],
                                ),
                              ),
                          ],
                        ),
                        IconButton.filled(
                          tooltip: 'New message',
                          icon: const Icon(Icons.edit_square, size: 20),
                          onPressed: () => select('people'),
                        ),
                      ],
                    ),
                  ),
                  if (!desktop && !together && widget.onSelectServer != null)
                    CompactServerSwitcher(
                      servers: servers,
                      selectedDomain: activeServer,
                      onSelectServer: widget.onSelectServer!,
                    ),
                  Padding(
                    padding: const EdgeInsets.fromLTRB(14, 0, 14, 8),
                    child: TextButton(
                      onPressed: jump,
                      style: TextButton.styleFrom(
                        backgroundColor: colors.surfaceContainerHigh,
                        textStyle: type.bodyMedium,
                        foregroundColor: colors.onSurfaceVariant,
                        shape: RoundedRectangleBorder(
                          borderRadius: BorderRadius.circular(16),
                        ),
                        padding: const EdgeInsets.symmetric(horizontal: 14),
                      ),
                      child: Row(
                        children: [
                          const Icon(Icons.search_rounded, size: 21),
                          const SizedBox(width: 10),
                          const Expanded(
                            child: Text(
                              'Search or jump to…',
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                          ),
                          if (desktop)
                            Text(
                              Theme.of(context).platform == TargetPlatform.macOS
                                  ? '⌘ K'
                                  : 'Ctrl K',
                              style: type.labelSmall?.copyWith(
                                fontFamily: 'Atkinson Hyperlegible Mono',
                              ),
                            ),
                        ],
                      ),
                    ),
                  ),
                  Expanded(
                    child: ListView(
                      padding: const EdgeInsets.fromLTRB(10, 0, 10, 12),
                      children: [
                        if (!desktop &&
                            MediaQuery.sizeOf(context).width >=
                                MediaQuery.textScalerOf(context).scale(12) * 27)
                          _MobileDestinations(unread: unread, select: select)
                        else
                          for (final item in _views)
                            _SidebarRow(
                              title: item.label,
                              leading: Icon(item.icon, size: 20),
                              selected:
                                  page == item.route ||
                                  item.route == 'inbox' && page == 'threads',
                              onTap: () => select(item.route),
                              count: item.route == 'inbox' ? unread : 0,
                            ),
                        _SideHeading(
                          'Rooms',
                          action: IconButton(
                            tooltip: 'Browse all rooms',
                            icon: const Icon(Icons.explore_outlined, size: 18),
                            onPressed: () => select('rooms'),
                          ),
                        ),
                        if (roomRows.isEmpty && spaces.isEmpty)
                          _SideNote(
                            bridge.home['settled'] == true
                                ? 'No rooms yet. Browse to create the first one.'
                                : 'Loading rooms…',
                          ),
                        if (multi && together)
                          for (final server in servers) ...[
                            _ServerHeader(
                              server: server,
                              onTap: () => widget.onSelectServer?.call(
                                '${server['domain']}',
                              ),
                            ),
                            ...body(context, '${server['domain']}'),
                          ]
                        else
                          ...body(context, null),
                        if (leftRooms.isNotEmpty) ...[
                          InkWell(
                            onTap: () => setState(
                              () => _showLeftRooms = !_showLeftRooms,
                            ),
                            borderRadius: BorderRadius.circular(8),
                            child: Padding(
                              padding: const EdgeInsets.fromLTRB(10, 8, 6, 4),
                              child: Row(
                                children: [
                                  Expanded(
                                    child: Text(
                                      'Rooms you left (${leftRooms.length})',
                                      style: type.labelSmall?.copyWith(
                                        color: colors.onSurfaceVariant,
                                        fontWeight: FontWeight.w700,
                                      ),
                                    ),
                                  ),
                                  Icon(
                                    _showLeftRooms
                                        ? Icons.expand_less
                                        : Icons.expand_more,
                                    size: 16,
                                    color: colors.onSurfaceVariant,
                                  ),
                                ],
                              ),
                            ),
                          ),
                          if (_showLeftRooms)
                            for (final lr in leftRooms)
                              ListTile(
                                dense: true,
                                contentPadding: const EdgeInsets.symmetric(
                                  horizontal: 10,
                                ),
                                leading: Icon(_roomIcon(lr), size: 18),
                                title: Text(
                                  _entryName(lr),
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                ),
                                trailing: TextButton(
                                  onPressed: () => perform(
                                    context,
                                    () => bridge.invoke('room.rejoinHome', {
                                      'jid': lr['jid'],
                                      'name': lr['name'],
                                    }),
                                  ),
                                  child: const Text('Rejoin'),
                                ),
                              ),
                        ],
                        const _SideHeading('Direct messages'),
                        if (direct.isEmpty)
                          const _SideNote('No conversations yet.'),
                        for (final r in direct)
                          row(r, r['groupDm'] == true, avatar: true),
                      ],
                    ),
                  ),
                  if (_hasCall(bridge))
                    _SidebarRow(
                      title: bridge.call['state'] == 'incoming'
                          ? 'Incoming call'
                          : 'Return to call',
                      leading: Icon(
                        Icons.phone_in_talk_outlined,
                        color: colors.tertiary,
                      ),
                      onTap: () => select('call'),
                    ),
                  Material(
                    color: colors.surfaceContainerHigh,
                    child: Padding(
                      padding: const EdgeInsets.fromLTRB(10, 6, 8, 6),
                      child: Row(
                        children: [
                          Expanded(
                            child: TextButton(
                              onPressed: () => select('profile'),
                              style: TextButton.styleFrom(
                                foregroundColor: colors.onSurface,
                                padding: const EdgeInsets.symmetric(
                                  horizontal: 8,
                                ),
                              ),
                              child: Row(
                                children: [
                                  _AccountAvatar(
                                    jid: '${bridge.session['jid']}',
                                    name: name,
                                    size: 34,
                                    online:
                                        bridge.topic('connection')['state'] ==
                                        'ready',
                                  ),
                                  const SizedBox(width: 12),
                                  Expanded(
                                    child: Text(
                                      name,
                                      style: type.titleSmall,
                                      overflow: TextOverflow.ellipsis,
                                    ),
                                  ),
                                ],
                              ),
                            ),
                          ),
                          IconButton(
                            tooltip: 'Settings',
                            icon: const Icon(Icons.settings_outlined),
                            onPressed: () => select('settings'),
                          ),
                          if (bridge.home['isCommunityOwner'] == true ||
                              (bridge.home['administeredTenants'] as List? ??
                                      const [])
                                  .isNotEmpty)
                            IconButton(
                              tooltip: 'Community administration',
                              icon: const Icon(
                                Icons.admin_panel_settings_outlined,
                              ),
                              onPressed: () => select('admin'),
                            ),
                        ],
                      ),
                    ),
                  ),
                ],
              ),
            );
          },
        ),
      ),
    );
  }

  Widget _spaceBlock(
    BuildContext context,
    Map<String, dynamic> space,
    List<Map<String, dynamic>> spRooms,
    Widget Function(Map<String, dynamic>, bool) row,
  ) {
    final bridge = widget.bridge;
    final colors = Theme.of(context).colorScheme;
    final type = Theme.of(context).textTheme;
    final key = '${space['serviceJid'] ?? ''}|${space['id'] ?? ''}';
    final collapsed = _collapsedSpaces.contains(key);
    final spaceUnread = _count(space, 'unread');
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        InkWell(
          onTap: () => setState(() {
            if (!_collapsedSpaces.add(key)) {
              _collapsedSpaces.remove(key);
            }
          }),
          borderRadius: BorderRadius.circular(8),
          child: ConstrainedBox(
            constraints: const BoxConstraints(minHeight: 48),
            child: Padding(
              padding: const EdgeInsets.fromLTRB(14, 0, 8, 0),
              child: Row(
                children: [
                  Icon(
                    collapsed ? Icons.chevron_right : Icons.expand_more,
                    size: 20,
                    color: colors.onSurfaceVariant,
                  ),
                  const SizedBox(width: 10),
                  Expanded(
                    child: Text(
                      '${space['name']}',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: type.labelLarge?.copyWith(
                        fontWeight: FontWeight.w700,
                      ),
                    ),
                  ),
                  if (collapsed && spaceUnread > 0)
                    Padding(
                      padding: const EdgeInsets.only(right: 4),
                      child: Badge(
                        label: Text('$spaceUnread'),
                        backgroundColor: colors.secondaryContainer,
                        textColor: colors.onSecondaryContainer,
                      ),
                    ),
                  if (space['isOwner'] == true)
                    IconButton(
                      tooltip: 'Customize Space',
                      icon: Icon(
                        Icons.edit_outlined,
                        size: 18,
                        color: colors.onSurfaceVariant,
                      ),
                      onPressed: () => showSpaceImageEditor(
                        context,
                        bridge: bridge,
                        space: space,
                      ),
                    ),
                ],
              ),
            ),
          ),
        ),
        if (!collapsed)
          for (final r in spRooms)
            Padding(
              padding: const EdgeInsets.only(left: 18),
              child: row(r, true),
            ),
      ],
    );
  }
}

/// The phone sidebar is itself the home route. Keep the other destinations
/// within reach without pushing conversations below the fold.
class _MobileDestinations extends StatelessWidget {
  const _MobileDestinations({required this.unread, required this.select});

  final int unread;
  final ValueChanged<String> select;

  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    return Row(
      children: [
        for (final item in _views)
          Expanded(
            child: Semantics(
              selected: item.route == '/',
              child: TextButton(
                onPressed: () => select(item.route),
                style: TextButton.styleFrom(
                  foregroundColor: item.route == '/'
                      ? colors.primary
                      : colors.onSurfaceVariant,
                  padding: const EdgeInsets.symmetric(vertical: 8),
                  textStyle: Theme.of(context).textTheme.labelMedium,
                ),
                child: Column(
                  children: [
                    Badge.count(
                      count: unread,
                      isLabelVisible: item.route == 'inbox' && unread > 0,
                      child: Icon(item.icon, size: 22),
                    ),
                    const SizedBox(height: 4),
                    Text(item.label),
                  ],
                ),
              ),
            ),
          ),
      ],
    );
  }
}

class _SidebarRow extends StatelessWidget {
  const _SidebarRow({
    required this.title,
    required this.leading,
    required this.onTap,
    this.subtitle,
    this.selected = false,
    this.count = 0,
  });
  final String title;
  final String? subtitle;
  final Widget leading;
  final bool selected;
  final int count;
  final VoidCallback onTap;
  @override
  Widget build(BuildContext context) {
    final c = Theme.of(context).colorScheme;
    return Semantics(
      selected: selected,
      button: true,
      child: Material(
        color: selected ? c.primaryContainer : Colors.transparent,
        borderRadius: BorderRadius.circular(14),
        child: InkWell(
          onTap: onTap,
          borderRadius: BorderRadius.circular(14),
          child: ConstrainedBox(
            constraints: BoxConstraints(
              minHeight: MediaQuery.sizeOf(context).width < _sidebarBreakpoint
                  ? 48
                  : 36,
            ),
            child: Padding(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
              child: Row(
                children: [
                  SizedBox(
                    width: 30,
                    child: IconTheme(
                      data: IconThemeData(
                        color: selected
                            ? c.onPrimaryContainer
                            : count > 0
                            ? c.primary
                            : c.onSurfaceVariant,
                      ),
                      child: leading,
                    ),
                  ),
                  const SizedBox(width: 12),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          title,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: Theme.of(context).textTheme.bodyMedium
                              ?.copyWith(
                                color: selected
                                    ? c.onPrimaryContainer
                                    : c.onSurface,
                                fontWeight: count > 0 || selected
                                    ? FontWeight.w700
                                    : FontWeight.w500,
                              ),
                        ),
                        if (subtitle != null)
                          Text(
                            subtitle!,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: Theme.of(context).textTheme.bodySmall
                                ?.copyWith(
                                  color: selected
                                      ? c.onPrimaryContainer
                                      : c.onSurfaceVariant,
                                ),
                          ),
                      ],
                    ),
                  ),
                  if (count > 0)
                    Badge(
                      label: Text(count > 99 ? '99+' : '$count'),
                      backgroundColor: c.primary,
                      textColor: c.onPrimary,
                    ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _SideHeading extends StatelessWidget {
  const _SideHeading(this.text, {this.action});
  final String text;
  final Widget? action;
  @override
  Widget build(BuildContext context) => Padding(
    padding: EdgeInsets.fromLTRB(
      8,
      action == null ? 20 : 6,
      0,
      action == null ? 8 : 0,
    ),
    child: Row(
      children: [
        Expanded(
          child: Semantics(
            header: true,
            child: Text(text, style: Theme.of(context).textTheme.titleMedium),
          ),
        ),
        ?action,
      ],
    ),
  );
}

class _SideNote extends StatelessWidget {
  const _SideNote(this.text);
  final String text;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.fromLTRB(12, 4, 12, 8),
    child: Text(
      text,
      style: Theme.of(context).textTheme.bodySmall?.copyWith(
        color: Theme.of(context).colorScheme.onSurfaceVariant,
      ),
    ),
  );
}

class _SubHeading extends StatelessWidget {
  const _SubHeading(this.label);
  final String label;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.fromLTRB(10, 10, 6, 4),
    child: Text(
      label,
      style: Theme.of(context).textTheme.labelSmall?.copyWith(
        color: Theme.of(context).colorScheme.onSurfaceVariant,
        fontWeight: FontWeight.w700,
      ),
    ),
  );
}

/// A server's title block in the all-servers view: tile, name from disco#info
/// (the domain when it has none), the domain beneath, and its unread.
class _ServerHeader extends StatelessWidget {
  const _ServerHeader({required this.server, this.onTap});
  final Map<String, dynamic> server;
  final VoidCallback? onTap;
  @override
  Widget build(BuildContext context) {
    final colors = Theme.of(context).colorScheme;
    final type = Theme.of(context).textTheme;
    final domain = '${server['domain'] ?? ''}';
    final name = '${server['name'] ?? domain}';
    final unread = _count(server, 'unread');
    final unreachable = server['unreachable'] == true;
    return Padding(
      padding: const EdgeInsets.fromLTRB(2, 8, 2, 4),
      child: Material(
        color: colors.surfaceContainerHigh,
        borderRadius: BorderRadius.circular(16),
        child: InkWell(
          onTap: onTap,
          borderRadius: BorderRadius.circular(16),
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 9),
            child: Row(
              children: [
                WaddleAvatar(name: name, size: 34),
                const SizedBox(width: 12),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        name,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: type.titleSmall,
                      ),
                      if (name != domain || unreachable)
                        Text(
                          unreachable ? '$domain · unreachable' : domain,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: type.bodySmall?.copyWith(
                            color: unreachable
                                ? colors.error
                                : colors.onSurfaceVariant,
                          ),
                        ),
                    ],
                  ),
                ),
                if (unread > 0)
                  Badge(
                    label: Text(unread > 99 ? '99+' : '$unread'),
                    backgroundColor: colors.primary,
                    textColor: colors.onPrimary,
                  ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}
