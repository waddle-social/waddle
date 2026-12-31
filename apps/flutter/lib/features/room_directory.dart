part of '../app.dart';

class _RoomDirectory extends StatefulWidget {
  const _RoomDirectory({required this.bridge, required this.onOpen});
  final WaddleBridge bridge;
  final _OpenEntry onOpen;
  @override
  State<_RoomDirectory> createState() => _RoomDirectoryState();
}

class _RoomDirectoryState extends State<_RoomDirectory> {
  String _query = '';
  bool _showLeftRooms = false;
  Future<void> _create() async {
    final args = await showDialog<Map<String, dynamic>>(
      context: context,
      useRootNavigator: false,
      builder: (_) => const _CreateRoomDialog(),
    );
    if (args == null || !mounted) return;
    await perform(context, () async {
      final created = await widget.bridge.invoke('room.create', args);
      if (mounted && created is Map && created['jid'] is String) {
        widget.onOpen({'jid': created['jid'], 'name': args['name']}, true);
      }
    });
  }

  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: widget.bridge,
    builder: (context, _) {
      final query = _query.toLowerCase();
      final rows = records(widget.bridge.home['rooms'])
          .where(
            (r) =>
                r['groupDm'] != true &&
                _entryName(r).toLowerCase().contains(query),
          )
          .toList();
      final leftRows = records(widget.bridge.home['leftRooms'])
          .where(
            (r) =>
                r['groupDm'] != true &&
                _entryName(r).toLowerCase().contains(query),
          )
          .toList();
      final colors = Theme.of(context).colorScheme;
      final type = Theme.of(context).textTheme;
      return Scaffold(
        appBar: AppBar(
          title: const Text('Rooms'),
          actions: [
            if (widget.bridge.home['canCreate'] == true)
              IconButton(
                tooltip: 'New room',
                onPressed: _create,
                icon: const Icon(Icons.add),
              ),
          ],
        ),
        body: Column(
          children: [
            Padding(
              padding: const EdgeInsets.all(16),
              child: TextField(
                decoration: const InputDecoration(
                  hintText: 'Find a room',
                  prefixIcon: Icon(Icons.search),
                ),
                onChanged: (v) => setState(() => _query = v),
              ),
            ),
            if (rows.isEmpty && leftRows.isEmpty)
              _SideNote(
                _query.isEmpty ? 'No rooms yet.' : 'No matching rooms.',
              ),
            Expanded(
              child: ListView(
                children: [
                  for (final r in rows)
                    ListTile(
                      leading: Icon(_roomIcon(r)),
                      title: Text(_entryName(r)),
                      subtitle: r['description'] == null
                          ? null
                          : Text('${r['description']}'),
                      onTap: () => widget.onOpen(r, true),
                    ),
                  if (leftRows.isNotEmpty) ...[
                    InkWell(
                      onTap: () =>
                          setState(() => _showLeftRooms = !_showLeftRooms),
                      child: Padding(
                        padding: const EdgeInsets.fromLTRB(16, 12, 16, 8),
                        child: Row(
                          children: [
                            Expanded(
                              child: Text(
                                'Rooms you left (${leftRows.length})',
                                style: type.labelMedium?.copyWith(
                                  color: colors.onSurfaceVariant,
                                  fontWeight: FontWeight.w700,
                                ),
                              ),
                            ),
                            Icon(
                              _showLeftRooms
                                  ? Icons.expand_less
                                  : Icons.expand_more,
                              size: 18,
                              color: colors.onSurfaceVariant,
                            ),
                          ],
                        ),
                      ),
                    ),
                    if (_showLeftRooms)
                      for (final lr in leftRows)
                        ListTile(
                          leading: Icon(_roomIcon(lr)),
                          title: Text(_entryName(lr)),
                          trailing: TextButton(
                            onPressed: () => perform(
                              context,
                              () => widget.bridge.invoke('room.rejoinHome', {
                                'jid': lr['jid'],
                                'name': lr['name'],
                              }),
                            ),
                            child: const Text('Rejoin'),
                          ),
                        ),
                  ],
                ],
              ),
            ),
          ],
        ),
      );
    },
  );
}
