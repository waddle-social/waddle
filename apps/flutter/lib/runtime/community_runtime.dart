part of 'surfaces_runtime.dart';

const _dtoWeekdayToIcal = {
  'sunday': 'SU',
  'monday': 'MO',
  'tuesday': 'TU',
  'wednesday': 'WE',
  'thursday': 'TH',
  'friday': 'FR',
  'saturday': 'SA',
};

const _icalWeekdayToDto = {
  'SU': 'sunday',
  'MO': 'monday',
  'TU': 'tuesday',
  'WE': 'wednesday',
  'TH': 'thursday',
  'FR': 'friday',
  'SA': 'saturday',
};

Map<String, dynamic>? _dtoDateToUi(dynamic raw) {
  if (raw is! Map) return null;
  if (raw['kind'] != null) return runtimeMap(raw);
  final kind = raw['type']?.toString();
  if (kind == 'date' && raw['date'] is String) {
    return {'kind': 'date', 'date': raw['date']};
  }
  final ms = raw['timestamp_ms'] ?? raw['ms'];
  if ((kind == 'date_time' || kind == 'date-time') && ms is num) {
    return {'kind': 'date-time', 'ms': ms.round()};
  }
  return null;
}

Map<String, dynamic>? _uiDateToDto(dynamic raw) {
  if (raw is! Map) return null;
  if (raw['type'] == 'date' || raw['type'] == 'date_time') {
    return runtimeMap(raw);
  }
  final kind = raw['kind']?.toString();
  if (kind == 'date' && raw['date'] is String) {
    return {'type': 'date', 'date': raw['date']};
  }
  final ms = raw['ms'] ?? raw['timestamp_ms'];
  if (ms is num) {
    return {'type': 'date_time', 'timestamp_ms': ms.round()};
  }
  return null;
}

String _dtoPartstatToUi(dynamic raw) => switch ('${raw ?? ''}'.toLowerCase()) {
  'accepted' => 'ACCEPTED',
  'declined' => 'DECLINED',
  'tentative' => 'TENTATIVE',
  'needs_action' || 'needs-action' => 'NEEDS-ACTION',
  _ => '${raw ?? ''}'.toUpperCase(),
};

String _uiPartstatToDto(String raw) => switch (raw.toLowerCase()) {
  'accepted' => 'accepted',
  'declined' => 'declined',
  'tentative' => 'tentative',
  'needs-action' || 'needs_action' => 'needs_action',
  _ => raw.toLowerCase(),
};

Map<String, dynamic>? _dtoRuleToUi(dynamic raw) {
  if (raw is! Map) return null;
  if (raw['freq'] != null) return runtimeMap(raw);
  final freq = raw['frequency']?.toString().toUpperCase();
  if (freq == null || freq.isEmpty) return null;
  final weekdays = (raw['weekdays'] as List? ?? const [])
      .map((day) => _dtoWeekdayToIcal['$day'.toLowerCase()])
      .whereType<String>()
      .toList();
  final monthDays = (raw['month_days'] as List? ?? const [])
      .whereType<num>()
      .map((d) => d.round())
      .toList();
  final end = runtimeMap(raw['end']);
  int? count;
  String? until;
  if (end['type'] == 'count' && end['count'] is num) {
    count = (end['count'] as num).round();
  } else if (end['type'] == 'until' && end['timestamp_ms'] is num) {
    until = DateTime.fromMillisecondsSinceEpoch(
      (end['timestamp_ms'] as num).round(),
      isUtc: true,
    ).toIso8601String();
  }
  return {
    'freq': freq,
    'interval': (raw['interval'] as num?)?.round() ?? 1,
    if (weekdays.isNotEmpty) 'by_day': weekdays,
    if (monthDays.isNotEmpty) 'by_month_day': monthDays,
    'count': ?count,
    'until': ?until,
  };
}

Map<String, dynamic>? _uiRuleToDto(dynamic raw) {
  if (raw is! Map) return null;
  if (raw['frequency'] != null && raw['end'] is Map) return runtimeMap(raw);
  final freq = raw['freq']?.toString().toLowerCase();
  if (freq == null || freq.isEmpty) return null;
  final weekdays = (raw['by_day'] as List? ?? const [])
      .map((code) => _icalWeekdayToDto['$code'.toUpperCase()])
      .whereType<String>()
      .toList();
  final monthDays = (raw['by_month_day'] as List? ?? const [])
      .whereType<num>()
      .map((d) => d.round())
      .toList();
  Map<String, dynamic> end = {'type': 'never'};
  if (raw['count'] is num) {
    end = {'type': 'count', 'count': (raw['count'] as num).round()};
  } else if (raw['until'] is String) {
    final parsed = DateTime.tryParse('${raw['until']}');
    if (parsed != null) {
      end = {'type': 'until', 'timestamp_ms': parsed.millisecondsSinceEpoch};
    }
  }
  return {
    'frequency': freq,
    'interval': (raw['interval'] as num?)?.round() ?? 1,
    'weekdays': weekdays,
    'month_days': monthDays,
    'end': end,
  };
}

Map<String, dynamic> _dtoEventToUi(Map<String, dynamic> row) {
  final overrides = <Map<String, dynamic>>[];
  for (final item in runtimeRows(row['overrides'])) {
    final rec = _dtoDateToUi(item['recurrence_id']);
    final dtstart = _dtoDateToUi(item['dtstart'] ?? item['start']);
    final dtend = _dtoDateToUi(item['dtend'] ?? item['end']);
    overrides.add({
      ...item,
      'recurrence_id': ?rec,
      'dtstart': ?dtstart,
      'dtend': ?dtend,
    });
  }
  final dtstart = _dtoDateToUi(row['dtstart'] ?? row['start']);
  final dtend = _dtoDateToUi(row['dtend'] ?? row['end']);
  final rrule = _dtoRuleToUi(row['rrule'] ?? row['recurrence']);
  final exdates = [
    for (final d in row['exdates'] as List? ?? row['excluded'] as List? ?? [])
      ?_dtoDateToUi(d),
  ];
  return {
    ...row,
    'dtstart': ?dtstart,
    'dtend': ?dtend,
    'rrule': ?rrule,
    if (exdates.isNotEmpty) 'exdates': exdates,
    if (overrides.isNotEmpty) 'overrides': overrides,
  };
}

Map<String, dynamic> _uiEventToDto(Map<String, dynamic> row) {
  final id = '${row['id'] ?? ''}';
  final uid = '${row['uid'] ?? id}';
  final start = _uiDateToDto(row['start'] ?? row['dtstart']);
  final end = _uiDateToDto(row['end'] ?? row['dtend']);
  final recurrence = _uiRuleToDto(row['recurrence'] ?? row['rrule']);
  final excluded = [
    for (final d in row['excluded'] as List? ?? row['exdates'] as List? ?? [])
      ?_uiDateToDto(d),
  ];
  final overrides = [
    for (final ov in runtimeRows(row['overrides']))
      {
        if (_uiDateToDto(ov['recurrence_id']) != null)
          'recurrence_id': _uiDateToDto(ov['recurrence_id']),
        if (ov['summary'] != null) 'summary': ov['summary'],
        if (ov['description'] != null) 'description': ov['description'],
        if (ov['location'] != null) 'location': ov['location'],
        if (_uiDateToDto(ov['start'] ?? ov['dtstart']) != null)
          'start': _uiDateToDto(ov['start'] ?? ov['dtstart']),
        if (_uiDateToDto(ov['end'] ?? ov['dtend']) != null)
          'end': _uiDateToDto(ov['end'] ?? ov['dtend']),
      },
  ];
  final attendees = [
    for (final person in runtimeRows(row['attendees']))
      {
        'uri': '${person['uri']}',
        'status': _uiPartstatToDto(
          '${person['status'] ?? person['partstat'] ?? 'needs_action'}',
        ),
      },
  ];
  return {
    'id': id,
    'uid': uid,
    'summary': '${row['summary'] ?? ''}',
    'description': row['description'],
    'location': row['location'],
    'organizer': row['organizer'],
    'workspace_room': row['workspace_room'],
    'start': start,
    'end': end,
    'attendees': attendees,
    'recurrence': recurrence,
    'excluded': excluded,
    'overrides': overrides,
  };
}

int _timestampMs(dynamic ms, dynamic iso) {
  if (ms is num) return ms.round();
  return DateTime.tryParse('$iso')?.millisecondsSinceEpoch ?? 0;
}

extension on SurfaceRuntime {
  Future<dynamic> _community(String method, Map<String, dynamic> args) async {
    final jid = _self;
    final domain = jid.split('@').last;
    final service = 'community.$domain';
    switch (method) {
      case 'community.feed':
        final posts = runtimeRows(
          await _rpc('fetch_feed', {
            'community_jid': service,
            'max_items': 100,
          }),
        );
        final normalized = [
          for (final row in posts)
            {
              ...row,
              if (row['published'] == null && row['published_ms'] is num)
                'published': DateTime.fromMillisecondsSinceEpoch(
                  (row['published_ms'] as num).round(),
                  isUtc: true,
                ).toIso8601String(),
            },
        ];
        return normalized..sort(
          (left, right) => _timestampMs(
            right['published_ms'],
            right['published'],
          ).compareTo(_timestampMs(left['published_ms'], left['published'])),
        );
      case 'community.post':
        var address = _optional(args['link']);
        if (args['picture'] == true) {
          final file = await _platform('file.pickFeedPicture');
          if (file == null) return null;
          address = _required(runtimeMap(file), 'url');
        }
        final link = address == null
            ? null
            : Uri.tryParse(
                address.contains('://') ? address : 'https://$address',
              );
        if (address != null &&
            (link == null ||
                !{'https', 'http'}.contains(link.scheme) ||
                link.host.isEmpty ||
                link.userInfo.isNotEmpty)) {
          throw const FormatException('Enter a valid web link.');
        }
        return _rpc('publish_feed_post', {
          'community_jid': service,
          'post': {
            if (_optional(args['title']) != null)
              'title': _optional(args['title']),
            'body': args['picture'] == true
                ? _optional(args['body']) ?? ''
                : _required(args, 'body'),
            if (link != null) 'link': link.toString(),
          },
        });
      case 'community.stories':
        final roster = runtimeRows(await _rpc('fetch_roster_contacts'));
        final owners = <String>{
          bareJid(jid),
          for (final entry in roster)
            if (entry['jid'] is String && (entry['jid'] as String).isNotEmpty)
              bareJid(entry['jid'] as String),
          if (args['authors'] is List)
            for (final extra in args['authors'] as List)
              if (extra is String && extra.isNotEmpty) bareJid(extra),
        }.toList();
        final items = <Map<String, dynamic>>[];
        // Keep a large roster from putting hundreds of IQs in flight at once.
        for (var i = 0; i < owners.length; i += 8) {
          final pages = await Future.wait(
            owners.skip(i).take(8).map((author) async {
              final rows = runtimeRows(
                await _rpc('fetch_stories', {
                  'author_jid': author,
                  'max_items': 100,
                }),
              );
              return rows.map((row) {
                final postedMs = row['posted_ms'];
                final expiresMs = row['expires_ms'];
                return {
                  ...row,
                  'author': author,
                  if (row['posted'] == null && postedMs is num)
                    'posted': DateTime.fromMillisecondsSinceEpoch(
                      postedMs.round(),
                      isUtc: true,
                    ).toIso8601String(),
                  if (row['expires'] == null && expiresMs is num)
                    'expires': DateTime.fromMillisecondsSinceEpoch(
                      expiresMs.round(),
                      isUtc: true,
                    ).toIso8601String(),
                };
              });
            }),
          );
          items.addAll(pages.expand((rows) => rows));
        }
        items.sort(
          (a, b) => _timestampMs(
            b['posted_ms'],
            b['posted'],
          ).compareTo(_timestampMs(a['posted_ms'], a['posted'])),
        );
        final seen = runtimeRows(
          await _rpc('fetch_story_reads'),
        ).map((read) => read['story_id'] ?? read['id']).toSet();
        final nowMs = DateTime.now().millisecondsSinceEpoch;
        return items
            .where((item) {
              final expiresMs = item['expires_ms'];
              if (expiresMs is num) return expiresMs.round() > nowMs;
              final expires = DateTime.tryParse('${item['expires']}');
              return item['expires'] == null ||
                  (expires != null && expires.isAfter(DateTime.now()));
            })
            .map((item) => {...item, 'read': seen.contains(item['id'])})
            .toList();
      case 'community.readStory':
        final id = _required(args, 'id');
        final pending = _storyReadWrite.then((_) async {
          final rawRows = runtimeRows(await _rpc('fetch_story_reads'));
          final reads = [
            for (final row in rawRows)
              if ((row['story_id'] ?? row['id']) is String)
                {
                  'story_id': (row['story_id'] ?? row['id']) as String,
                  'read_at_ms':
                      (row['read_at_ms'] as num?)?.round() ??
                      DateTime.tryParse(
                        '${row['at']}',
                      )?.millisecondsSinceEpoch ??
                      0,
                },
          ];
          if (reads.any((row) => row['story_id'] == id)) return;
          await _rpc('publish_story_reads', {
            'reads': [
              ...reads,
              {
                'story_id': id,
                'read_at_ms': DateTime.now().millisecondsSinceEpoch,
              },
            ],
          });
        });
        _storyReadWrite = pending.catchError((Object _) {});
        return pending;
      case 'community.publishStory':
        final capture = args['capture'];
        final file = capture is Map
            ? await _platform('file.uploadStoryCapture', runtimeMap(capture))
            : await _platform('file.pickStoryMedia');
        if (file == null) return null;
        final published = runtimeMap(
          await _rpc('publish_story', {
            'post': {
              'body': _optional(args['body']),
              'media_url': file['url'],
              'media_type': file['media_type'],
            },
          }),
        );
        if (published['id'] is String) {
          await _community('community.readStory', {'id': published['id']});
        }
        return published;
      case 'community.storyReactions':
        return _rpc('fetch_story_reactions', {
          'author_jid': _required(args, 'author'),
          'story_id': _required(args, 'id'),
        });
      case 'community.setStoryReactions':
        return _rpc('set_story_reactions', {
          'author_jid': _required(args, 'author'),
          'story_id': _required(args, 'id'),
          'emojis': List<String>.from(args['emojis'] as List),
        });
      case 'community.events':
        final raw = runtimeRows(
          await _rpc('fetch_community_events', {'community_jid': service}),
        );
        final masters = <Map<String, dynamic>>[];
        final overrides = <String, List<Map<String, dynamic>>>{};
        final responses = <String, Map<String, dynamic>>{};
        for (final entry in raw) {
          final row = _dtoEventToUi(entry);
          final uid = row['uid'];
          if (uid is! String) continue;
          if (row['recurrence_id'] != null) {
            (overrides[uid] ??= []).add(row);
            continue;
          }
          final attendees = runtimeRows(row['attendees']);
          final isReply =
              attendees.length == 1 &&
              (row['summary'] ?? '') == '' &&
              row['id'] != uid;
          if (!isReply) masters.add(row);
          for (final person in attendees) {
            final uri = Uri.tryParse('${person['uri']}');
            if (uri?.scheme != 'xmpp') continue;
            final who = uri!.path;
            if (isReply && row['id'] != '$uid-rsvp-${who.split('@').first}') {
              continue;
            }
            final target = (responses[uid] ??= {});
            final partstat = _dtoPartstatToUi(
              person['status'] ?? person['partstat'],
            );
            if (isReply) {
              target[who] = partstat;
            } else {
              target.putIfAbsent(who, () => partstat);
            }
          }
        }
        return [
          for (final row in masters)
            {
              ...row,
              'overrides': [
                ...runtimeRows(row['overrides']),
                ...?overrides[row['uid']],
              ],
              'responses': responses[row['uid']] ?? {},
            },
        ];
      case 'community.createEvent':
        final input = runtimeMap(args['event']);
        if (input['dtstart'] is! Map && input['start'] is! Map) {
          throw ArgumentError('Choose a start date.');
        }
        final dto = _uiEventToDto({
          ...input,
          'organizer': input['organizer'] ?? 'xmpp:$jid',
        });
        return _rpc('publish_community_event', {
          'community_jid': service,
          'event': dto,
        });
      case 'community.editEvent':
        final id = _required(args, 'id');
        final raw = runtimeRows(
          await _rpc('fetch_community_events', {'community_jid': service}),
        );
        final existing = raw
            .where((e) => e['id'] == id || e['uid'] == id)
            .firstOrNull;
        final base = existing != null
            ? _dtoEventToUi(existing)
            : {'id': id, 'uid': id};
        final edit = runtimeMap(args['event']);
        final fields = Set<String>.from(args['fields'] as List? ?? const []);
        final occurrence = _uiDateToDto(args['occurrence']);
        if (occurrence == null) {
          final merged = {...base};
          for (final key in fields.isEmpty ? edit.keys : fields) {
            if (key == 'rrule') {
              merged['rrule'] = edit['rrule'];
              merged.remove('recurrence');
            } else if (key == 'dtstart') {
              merged['dtstart'] = edit['dtstart'];
              merged.remove('start');
            } else if (key == 'dtend') {
              merged['dtend'] = edit['dtend'];
              merged.remove('end');
            } else {
              merged[key] = edit[key];
            }
          }
          return _rpc('publish_community_event', {
            'community_jid': service,
            'event': _uiEventToDto(merged),
          });
        }
        final currentOverrides = runtimeRows(base['overrides']);
        final occurrenceMs = occurrence['timestamp_ms'];
        final occurrenceDate = occurrence['date'];
        final nextOverride = <String, dynamic>{
          'recurrence_id': _dtoDateToUi(occurrence),
          for (final key in fields)
            if (edit.containsKey(key)) key: edit[key],
        };
        final updatedOverrides = [
          for (final ov in currentOverrides)
            if (!(_uiDateToDto(ov['recurrence_id'])?['date'] ==
                    occurrenceDate &&
                _uiDateToDto(ov['recurrence_id'])?['timestamp_ms'] ==
                    occurrenceMs))
              ov,
          nextOverride,
        ];
        return _rpc('publish_community_event', {
          'community_jid': service,
          'event': _uiEventToDto({...base, 'overrides': updatedOverrides}),
        });
      case 'community.rsvp':
        return _rpc('rsvp_community_event', {
          'community_jid': service,
          'uid': _required(args, 'id'),
          'self_jid': jid,
          'status': _uiPartstatToDto(_required(args, 'response')),
        });
      case 'community.cancelEvent':
        final occurrence = _uiDateToDto(args['occurrence']);
        if (occurrence != null) {
          return _rpc('cancel_community_event_occurrence', {
            'community_jid': service,
            'item_id': _required(args, 'id'),
            'occurrence': occurrence,
          });
        }
        return _rpc('retract_community_event', {
          'community_jid': service,
          'item_id': _required(args, 'id'),
        });
      default:
        throw UnsupportedError(method);
    }
  }
}
