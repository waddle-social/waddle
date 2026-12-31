import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/design.dart';
import 'package:waddle_flutter/features/peer_avatar.dart';
import 'package:waddle_flutter/peer_photos.dart';

const peer = 'alex@remote.example';
final png = base64Decode(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==',
);

void main() {
  testWidgets('remote views share retries, refreshes and removal', (
    tester,
  ) async {
    final reads = <Completer<Uint8List?>>[];
    final bridge = WaddleBridge(
      events: const Stream.empty(),
      commandInvoker: (method, args) {
        expectSync(method, 'profile.avatarBytes');
        expectSync(args['jid'], peer);
        final read = Completer<Uint8List?>();
        reads.add(read);
        return read.future;
      },
    );
    addTearDown(bridge.dispose);
    bridge.acceptEvent({
      'generation': 1,
      'topic': 'session',
      'data': {'jid': 'me@example.org', 'state': 'ready'},
    });
    bridge.acceptEvent({
      'generation': 1,
      'topic': 'connection',
      'data': {'state': 'ready'},
    });
    void changed({bool removed = false, int generation = 1}) =>
        bridge.acceptEvent({
          'generation': generation,
          'topic': 'peerAvatar',
          'data': {'jid': peer, 'removed': removed},
        });
    final views = Directionality(
      textDirection: TextDirection.ltr,
      child: Row(
        children: [
          for (final jid in [peer, '$peer/mobile'])
            PeerAvatar(bridge: bridge, jid: jid, name: 'Alex', size: 36),
        ],
      ),
    );
    void check(Uint8List? expected) {
      final avatars = tester.widgetList<WaddleAvatar>(
        find.byType(WaddleAvatar),
      );
      expect(avatars, hasLength(2));
      expect(
        avatars.every((avatar) => identical(avatar.bytes, expected)),
        isTrue,
      );
    }

    await tester.pumpWidget(views);
    expect(reads, hasLength(1));
    reads.single.completeError(TimeoutException('peer timeout'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 2));
    expect(reads, hasLength(2));
    reads.last.complete(png);
    await tester.pumpAndSettle();
    check(png);
    await tester.pumpWidget(const SizedBox.shrink());
    await tester.pumpWidget(views);
    check(png);
    expect(reads, hasLength(2));

    changed();
    await tester.pump();
    expect(reads, hasLength(3));
    reads.last.completeError(TimeoutException('transient'));
    await tester.pump();
    check(png);
    await tester.pump(const Duration(seconds: 2));
    final updated = Uint8List.fromList(png);
    reads.last.complete(updated);
    await tester.pumpAndSettle();
    check(updated);

    changed();
    await tester.pump();
    changed(removed: true);
    reads.last.complete(png);
    await tester.pumpAndSettle();
    check(null);
    expect(reads, hasLength(5));
    expect(bridge.error, isNull);
    expect(bridge.topic('peerAvatar'), isEmpty);
    changed();
    await tester.pump();
    changed(generation: 2);
    reads.last.complete(png);
    await tester.pumpAndSettle();
    check(null);
    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets(
    'bounded retries stop when hidden and never retry a definitive miss',
    (tester) async {
      var attempts = 0;
      final photos = PeerPhotos((_) async {
        attempts++;
        if (attempts == 5) return null;
        throw TimeoutException('unreachable');
      }, connected: true);
      addTearDown(photos.dispose);
      photos.watch(peer);
      await tester.pump();
      for (final seconds in [2, 8, 60]) {
        await tester.pump(Duration(seconds: seconds));
      }
      expect(attempts, 3);
      photos.changed(peer, removed: false);
      await tester.pump();
      photos.release(peer);
      await tester.pump(const Duration(minutes: 1));
      expect(attempts, 4);
      photos.watch(peer);
      await tester.pump();
      await tester.pump(const Duration(minutes: 1));
      expect(attempts, 5);
    },
  );
}
