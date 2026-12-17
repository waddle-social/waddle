part of 'conversation_runtime.dart';

Map<String, dynamic> _localAttachment(Map<String, dynamic> file) {
  final encrypted = runtimeMap(file['encrypted']);
  return {
    'url': file['url'],
    'name': file['name'],
    'media_type': file['media_type'],
    'size': file['size'],
    'inline': file['disposition'] == 'inline',
    'hashes': runtimeRows(file['hashes']),
    'encryption': encrypted.isEmpty
        ? null
        : {
            'cipher': encrypted['cipher'],
            'key_b64': encrypted['key_b64'],
            'iv_b64': encrypted['iv_b64'],
            'sha256_b64': runtimeRows(encrypted['hashes'])
                .where((row) => row['algo'] == 'sha-256')
                .map((row) => row['value_b64'])
                .toList(),
            'sources': encrypted['sources'] ?? [],
          },
  };
}

Map<String, dynamic> _sharedAttachment(Map<String, dynamic> attachment) {
  final encryption = runtimeMap(attachment['encryption']);
  return {
    'url': attachment['url'],
    'name': attachment['name'],
    'media_type': attachment['media_type'],
    'size': attachment['size'],
    'disposition': attachment['inline'] == true ? 'inline' : 'attachment',
    'hashes': runtimeRows(attachment['hashes']),
    'encrypted': encryption.isEmpty
        ? null
        : {
            'cipher': encryption['cipher'],
            'key_b64': encryption['key_b64'],
            'iv_b64': encryption['iv_b64'],
            'hashes': [
              for (final hash in (encryption['sha256_b64'] as List? ?? []))
                {'algo': 'sha-256', 'value_b64': hash},
            ],
            'sources': encryption['sources'] ?? [],
          },
  };
}

List<Map<String, dynamic>> _filePresentation(
  List<Map<String, dynamic>> files,
) => [
  for (var index = 0; index < files.length; index++)
    {
      'id': '$index',
      'contentRevision': crypto.sha256
          .convert(utf8.encode(jsonEncode(files[index])))
          .toString(),
      'name': files[index]['name'],
      'mimeType': files[index]['media_type'],
      'size': files[index]['size'],
      'width': files[index]['width'],
      'height': files[index]['height'],
      'encrypted': files[index]['encrypted'] != null,
      if (files[index]['encrypted'] == null) 'url': files[index]['url'],
    },
];

/// Wire code-point range moved into the display body, or null when the
/// range overlaps the removed XEP-0428 reply fallback or leaves the body.
(int, int)? _displayRange(
  int first,
  int last,
  Object? fallbackStart,
  Object? fallbackEnd,
  int displayLength,
) {
  final removed =
      fallbackStart is int &&
          fallbackEnd is int &&
          fallbackStart >= 0 &&
          fallbackEnd >= fallbackStart
      ? fallbackEnd - fallbackStart
      : 0;
  if (first < 0 || last <= first) return null;
  if (removed > 0) {
    if (first >= (fallbackEnd as int)) {
      first -= removed;
      last -= removed;
    } else if (last > (fallbackStart as int)) {
      return null;
    }
  }
  return last > displayLength ? null : (first, last);
}

/// The bare JID a XEP-0372 `xmpp:` mention URI names, or null.
String? _mentionJid(String uri) {
  if (!uri.startsWith('xmpp:')) return null;
  var rest = uri.substring(5);
  final query = rest.indexOf('?');
  if (query >= 0) rest = rest.substring(0, query);
  try {
    rest = Uri.decodeComponent(rest);
  } on FormatException {
    return null;
  }
  final bare = rest.split('/').first;
  return bare.contains('@') ? bare.toLowerCase() : null;
}

bool _mentionWordChar(int rune) =>
    (rune >= 0x30 && rune <= 0x39) ||
    (rune >= 0x41 && rune <= 0x5a) ||
    (rune >= 0x61 && rune <= 0x7a) ||
    rune == 0x5f ||
    rune > 0x7f &&
        String.fromCharCode(rune).toLowerCase() !=
            String.fromCharCode(rune).toUpperCase();

/// Mentions to highlight in a displayed body: XEP-0372 references first,
/// then plain `@Name` text matching a room participant's display name or
/// nick (longest name wins). `@everyone` / `@here` highlight without a
/// target and keep their typed text. Each entry is
/// `{start, end, jid, label}` over display code points; a null `label`
/// keeps the typed text, otherwise the range reads as the label (the
/// person's name, no `@`).
List<Map<String, dynamic>> _displayMentions({
  required String body,
  required List<Map<String, dynamic>> references,
  required List<Map<String, dynamic>> candidates,
  Object? fallbackStart,
  Object? fallbackEnd,
}) {
  final runes = body.runes.toList();
  final taken = <(int, int)>[];
  final result = <Map<String, dynamic>>[];
  String? nameOf(String jid) {
    for (final candidate in candidates) {
      if (candidate['jid'] == jid) return _optional(candidate['name']);
    }
    return null;
  }

  for (final reference in references) {
    final type = reference['ref_type'];
    if ((type is Map ? type['type'] : type) != 'mention') continue;
    final first = reference['begin'] ?? reference['start'];
    final last = reference['end'];
    final jid = _mentionJid(_string(reference['uri']));
    if (first is! int || last is! int || jid == null) continue;
    final range = _displayRange(
      first,
      last,
      fallbackStart,
      fallbackEnd,
      runes.length,
    );
    if (range == null) continue;
    taken.add(range);
    result.add({
      'start': range.$1,
      'end': range.$2,
      'jid': jid,
      'label': nameOf(jid) ?? jid.split('@').first,
    });
  }

  final names = <({String text, String jid})>[
    for (final candidate in candidates)
      for (final text in {
        _optional(candidate['name']),
        _optional(candidate['nick']),
      })
        if (text != null && text.trim().isNotEmpty)
          (text: text.trim(), jid: _string(candidate['jid'])),
    (text: 'everyone', jid: ''),
    (text: 'here', jid: ''),
  ]..sort((one, two) => two.text.length.compareTo(one.text.length));

  var index = 0;
  while (index < runes.length) {
    if (runes[index] != 0x40 ||
        index > 0 && !_isMentionSpace(runes[index - 1])) {
      index++;
      continue;
    }
    ({String text, String jid})? hit;
    var width = 0;
    for (final name in names) {
      final nameRunes = name.text.runes.toList();
      final end = index + 1 + nameRunes.length;
      if (end > runes.length) continue;
      var matches = true;
      for (var offset = 0; offset < nameRunes.length; offset++) {
        if (String.fromCharCode(runes[index + 1 + offset]).toLowerCase() !=
            String.fromCharCode(nameRunes[offset]).toLowerCase()) {
          matches = false;
          break;
        }
      }
      if (matches && (end == runes.length || !_mentionWordChar(runes[end]))) {
        hit = name;
        width = nameRunes.length;
        break;
      }
    }
    if (hit == null ||
        taken.any(
          (range) => index < range.$2 && index + 1 + width > range.$1,
        )) {
      index++;
      continue;
    }
    result.add({
      'start': index,
      'end': index + 1 + width,
      'jid': hit.jid,
      'label': hit.jid.isEmpty
          ? null
          : String.fromCharCodes(runes.sublist(index + 1, index + 1 + width)),
    });
    index += 1 + width;
  }
  result.sort(
    (one, two) => (one['start'] as int).compareTo(two['start'] as int),
  );
  return result;
}

bool _isMentionSpace(int rune) =>
    rune == 0x20 ||
    rune == 0x09 ||
    rune == 0x0a ||
    rune == 0x0d ||
    rune == 0xa0;

List<Map<String, dynamic>> _displayMarkup(
  Map<String, dynamic> raw,
  int displayLength,
) {
  final start = raw['reply_fallback_start'];
  final end = raw['reply_fallback_end'];
  final removed = start is int && end is int && start >= 0 && end >= start
      ? end - start
      : 0;
  final result = <Map<String, dynamic>>[];
  for (final span in runtimeRows(raw['markup_spans'])) {
    var first = span['start'];
    var last = span['end'];
    if (first is! int || last is! int || first < 0 || last <= first) {
      continue;
    }
    if (removed > 0) {
      if (first >= (end as int)) {
        first -= removed;
        last -= removed;
      } else if (last > (start as int)) {
        continue;
      }
    }
    if (last > displayLength) {
      continue;
    }
    result.add({
      'start': first,
      'end': last,
      'kind': span['span_type'],
      'uri': span['uri'],
    });
  }
  return result;
}

Map<String, dynamic> _scorePresentation(Map<String, dynamic> scores) => {
  'modelVersion': scores['model_version'],
  'scores': [
    for (final score in runtimeRows(scores['scores']))
      {
        'category': score['category'],
        'probability': score['probability'],
        'taxonomyVersion': score['taxonomy_version'],
      },
  ],
};

Map<String, dynamic> _projectRow(
  Map<String, dynamic> row,
  Map<String, dynamic> raw,
  List<Map<String, dynamic>> files,
  bool group,
  String ownJid,
  Set<String> pins,
  List<Map<String, dynamic>> mentionCandidates,
) {
  final deleted = row['retracted'] == true;
  final body = deleted ? 'Message removed' : _string(row['body']);
  final reply = runtimeMap(row['reply']);
  final scores = runtimeMap(row['scores']);
  final call = runtimeMap(raw['call_thread']);
  final ended = runtimeMap(raw['call_thread_ended']);
  return {
    'id': row['id'],
    'presentationId': row['id'],
    'body': body,
    if (row['archive_id'] != null) 'archiveId': row['archive_id'],
    'isLocalEcho': row['local_echo'] == true,
    'author': row['own'] == true ? 'You' : row['sender'],
    'authorJid':
        row['author_id'] ??
        (row['own'] == true ? ownJid : raw['_author_stamp']),
    // Full occupant identity remains a fallback identity, never a claimed real JID.
    'senderId': group ? raw['from'] : row['author_id'],
    'mine': row['own'] == true,
    'timestamp': DateTime.fromMillisecondsSinceEpoch(
      (row['timestamp_ms'] as num? ?? 0).toInt(),
      isUtc: true,
    ).toIso8601String(),
    'threadId': row['thread'],
    'threadTargetId': row['thread'] ?? row['reference_id'] ?? row['id'],
    'subthreadTargetId': row['reference_id'],
    'replyTo': reply['target_id'],
    if (reply.isNotEmpty)
      'replyPreview': {
        'author': reply['sender'],
        'body': reply['target_retracted'] == true
            ? 'Message removed'
            : reply['snippet'],
        'deleted': reply['target_retracted'] == true,
      },
    'edited': row['edited'] == true,
    'deleted': deleted,
    'rejected': row['delivery'] == 'failed',
    'pending': false, 'pinned': pins.contains(row['reference_id']),
    'reactions': [
      for (final reaction in runtimeRows(row['reactions']))
        {
          'emoji': reaction['emoji'],
          'count': reaction['count'],
          'mine': reaction['own'] == true,
        },
    ],
    'files': deleted ? <Map<String, dynamic>>[] : _filePresentation(files),
    'markup': deleted || row['edited'] == true
        ? <Map<String, dynamic>>[]
        : _displayMarkup(raw, body.runes.length),
    'mentions': deleted
        ? <Map<String, dynamic>>[]
        : _displayMentions(
            body: body,
            references: runtimeRows(raw['references']),
            candidates: mentionCandidates,
            fallbackStart: raw['reply_fallback_start'],
            fallbackEnd: raw['reply_fallback_end'],
          ),
    'sticker': raw['is_sticker'] == true,
    'linkPreviews': deleted
        ? <Map<String, dynamic>>[]
        : [
            for (final preview in runtimeRows(raw['link_previews']))
              {
                'url': preview['original_url'],
                'title': preview['title'],
                'description': preview['description'],
              },
          ],
    'isCallRow': call.isNotEmpty || ended.isNotEmpty,
    if (call.isNotEmpty) 'call': call,
    if (ended.isNotEmpty) 'callEnded': ended,
    if (scores.isNotEmpty) 'safetyScores': _scorePresentation(scores),
    if (scores.isNotEmpty) 'scoreBadges': row['score_badges'],
  };
}

Map<String, dynamic> _projectPending(
  _Outbound row,
  List<Map<String, dynamic>> mentionCandidates,
) {
  final options = row.options;
  final fallback = runtimeMap(options['fallback']);
  return {
    'id': 'pending:${row.id}',
    'presentationId': 'pending:${row.id}',
    'localId': row.id,
    'isLocalEcho': true,
    'body': row.body,
    'mine': true,
    'author': 'You',
    'authorJid': row.owner,
    'timestamp': DateTime.fromMillisecondsSinceEpoch(
      row.timestamp,
      isUtc: true,
    ).toIso8601String(),
    'pending': true,
    'failed': row.failed,
    'queued': row.data['status'] == 'queued',
    'acked': row.acked,
    'rejected': row.data['rejected'] == true,
    if (row.data['rejectionReason'] != null)
      'rejectionReason': row.data['rejectionReason'],
    'threadId': row.thread,
    'replyTo': runtimeMap(options['reply'])['message_id'],
    'files': _filePresentation(runtimeRows(options['shared_files'])),
    'reactions': <Map<String, dynamic>>[],
    'markup': _displayMarkup({
      'markup_spans': options['markup_spans'],
      'reply_fallback_start': fallback['start'],
      'reply_fallback_end': fallback['end'],
    }, row.body.runes.length),
    'mentions': _displayMentions(
      body: row.body,
      references: runtimeRows(options['references']),
      candidates: mentionCandidates,
      fallbackStart: fallback['start'],
      fallbackEnd: fallback['end'],
    ),
  };
}

List<Map<String, dynamic>> _threadSummaries(List<Map<String, dynamic>> items) {
  final threads = <String, List<Map<String, dynamic>>>{};
  for (final item in items) {
    final thread = _optional(item['thread']);
    if (thread != null && !_identities(item).contains(thread)) {
      threads.putIfAbsent(thread, () => []).add(item);
    }
  }
  final result = <Map<String, dynamic>>[];
  for (final entry in threads.entries) {
    final root = items
        .where((row) => _identities(row).contains(entry.key))
        .firstOrNull;
    final latest = entry.value.last;
    result.add({
      'threadId': entry.key,
      'author': root?['sender'] ?? latest['sender'],
      'body': root?['retracted'] == true
          ? 'Message removed'
          : root?['body'] ?? latest['body'],
      'replyCount': entry.value.length,
      'timestamp': DateTime.fromMillisecondsSinceEpoch(
        (latest['timestamp_ms'] as num).toInt(),
        isUtc: true,
      ).toIso8601String(),
    });
  }
  result.sort(
    (one, two) =>
        _string(two['timestamp']).compareTo(_string(one['timestamp'])),
  );
  return result;
}

String? _previewUrl(String body) {
  final match = RegExp(r'https://[^\s<>]+').firstMatch(body);
  final uri = match == null ? null : Uri.tryParse(match.group(0)!);
  return uri != null && uri.host.contains('.') && uri.userInfo.isEmpty
      ? uri.toString()
      : null;
}
