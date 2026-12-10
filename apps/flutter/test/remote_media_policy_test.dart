// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/conversation.dart';
import 'package:waddle_flutter/features/message_media.dart';
import 'package:waddle_flutter/runtime/remote_media_policy.dart';

void main() {
  group('MediaHost', () {
    test('normalizes case, whitespace, and trailing dot', () {
      final host = MediaHost('  MUC.Example.COM. ');
      expect(host.canonical, 'muc.example.com');
      expect(host.hasLabels, isTrue);
      expect(MediaHost('bad..host').hasLabels, isFalse);
      expect(MediaHost('').hasLabels, isFalse);
    });

    test('distinguishes account hosts from muc/spaces room hosts', () {
      final account = MediaHost('waddle.social');
      expect(MediaHost('WADDLE.social.').isHomeAccountHost(account), isTrue);
      expect(
        MediaHost('muc.waddle.social').isHomeAccountHost(account),
        isFalse,
      );

      expect(MediaHost('waddle.social').isHomeRoomHost(account), isTrue);
      expect(MediaHost('muc.waddle.social').isHomeRoomHost(account), isTrue);
      expect(MediaHost('spaces.waddle.social').isHomeRoomHost(account), isTrue);
      expect(
        MediaHost('conference.waddle.social').isHomeRoomHost(account),
        isFalse,
      );
      expect(MediaHost('muc.foreign.chat').isHomeRoomHost(account), isFalse);
    });
  });

  group('RemoteMediaPolicy', () {
    final policy = RemoteMediaPolicy('me@waddle.social/device1');

    test('allows unedited local echo even in foreign room', () {
      final decision = policy.decision(
        conversationJid: 'lounge@muc.foreign.chat',
        isRoom: true,
        isLocalEcho: true,
      );
      expect(decision.isAllowed, isTrue);
    });

    test('withholds edited local echo in foreign room unless local send', () {
      final withheld = policy.decision(
        conversationJid: 'lounge@muc.foreign.chat',
        isRoom: true,
        isLocalEcho: true,
        isEdited: true,
      );
      expect(withheld.isAllowed, isFalse);
      expect(withheld.host?.canonical, 'muc.foreign.chat');

      final matched = policy.decision(
        conversationJid: 'lounge@muc.foreign.chat',
        isRoom: true,
        isLocalEcho: true,
        isEdited: true,
        matchesLocalRoomSend: true,
      );
      expect(matched.isAllowed, isTrue);
    });

    test('evaluates room host and author provenance including corrections', () {
      expect(
        policy
            .decision(
              conversationJid: 'general@muc.waddle.social',
              isRoom: true,
              authorJid: 'alice@waddle.social/phone',
            )
            .isAllowed,
        isTrue,
      );

      final foreignAuthor = policy.decision(
        conversationJid: 'general@spaces.waddle.social',
        isRoom: true,
        authorJid: 'alice@matrix.example/web',
      );
      expect(foreignAuthor.isAllowed, isFalse);
      expect(foreignAuthor.host?.canonical, 'matrix.example');

      final foreignEdit = policy.decision(
        conversationJid: 'general@muc.waddle.social',
        isRoom: true,
        authorJid: 'alice@waddle.social',
        correctionAuthorJid: 'mallory@evil.test',
      );
      expect(foreignEdit.isAllowed, isFalse);
      expect(foreignEdit.host?.canonical, 'evil.test');

      final foreignRoom = policy.decision(
        conversationJid: 'offtopic@muc.other.org',
        isRoom: true,
        authorJid: 'me@waddle.social',
      );
      expect(foreignRoom.isAllowed, isFalse);
      expect(foreignRoom.host?.canonical, 'muc.other.org');

      final matchedRoomSend = policy.decision(
        conversationJid: 'offtopic@muc.other.org',
        isRoom: true,
        authorJid: 'me@waddle.social',
        matchesLocalRoomSend: true,
      );
      expect(matchedRoomSend.isAllowed, isTrue);
    });

    test('evaluates direct message provenance including missing author', () {
      expect(
        policy
            .decision(
              conversationJid: 'bob@waddle.social',
              isRoom: false,
              authorJid: 'bob@waddle.social/desktop',
            )
            .isAllowed,
        isTrue,
      );

      final foreignDm = policy.decision(
        conversationJid: 'carol@fediverse.test',
        isRoom: false,
        authorJid: 'carol@fediverse.test',
      );
      expect(foreignDm.isAllowed, isFalse);
      expect(foreignDm.host?.canonical, 'fediverse.test');

      final missingAuthorDm = policy.decision(
        conversationJid: 'bob@waddle.social',
        isRoom: false,
        authorJid: null,
      );
      expect(missingAuthorDm.isAllowed, isFalse);
      expect(missingAuthorDm.host, isNull);
    });
  });

  group('MediaURLDigest & RemoteMediaConsent', () {
    test(
      'separates media kinds and tracks archive/row consent across edits',
      () {
        final msg1 = <String, dynamic>{
          'id': 'stanza-1',
          'presentationId': 'pres-1',
          'archiveId': 'mam-42',
          'files': [
            {'url': 'https://cdn.example/a.png', 'mimeType': 'image/png'},
          ],
          'linkPreviews': [
            {'imageUrl': 'https://cdn.example/thumb.jpg'},
          ],
        };
        final d1 = MediaURLDigest.fromMessage(msg1);
        final msg2 = <String, dynamic>{
          ...msg1,
          'files': [
            {'url': 'https://cdn.example/b.png', 'mimeType': 'image/png'},
          ],
        };
        final d2 = MediaURLDigest.fromMessage(msg2);
        expect(d1, isNot(d2));

        final retracted = MediaURLDigest.fromMessage({
          ...msg1,
          'deleted': true,
        });
        expect(retracted, MediaURLDigest.fromUrls());

        final consent = RemoteMediaConsent();
        expect(consent.isAllowed('room@muc.other', msg1, d1), isFalse);
        consent.grantMessage('room@muc.other', msg1, d1);
        expect(consent.isAllowed('room@muc.other', msg1, d1), isTrue);
        // Same archive ID with different row ID matches original digest.
        expect(
          consent.isAllowed('room@muc.other', {
            'id': 'other-row',
            'archiveId': 'mam-42',
          }, d1),
          isTrue,
        );
        // Updated URL digest invalidates consent until user re-approves.
        expect(consent.isAllowed('room@muc.other', msg2, d2), isFalse);

        consent.trustHost('CDN.Other.org.');
        expect(
          consent.isAllowed(
            'room@muc.other',
            msg2,
            d2,
            withheldHost: MediaHost('cdn.other.org'),
          ),
          isTrue,
        );

        consent.clear();
        expect(consent.trustedHosts, isEmpty);
        expect(
          consent.isAllowed(
            'room@muc.other',
            msg1,
            d1,
            withheldHost: MediaHost('cdn.other.org'),
          ),
          isFalse,
        );
      },
    );
  });

  group('URL safety and inline media guards', () {
    test(
      'isSafeHttpsUrl enforces https, non-empty host, and empty userInfo',
      () {
        expect(isSafeHttpsUrl('https://cdn.example.org/pic.png'), isTrue);
        expect(isSafeHttpsUrl('http://cdn.example.org/pic.png'), isFalse);
        expect(isSafeHttpsUrl('file:///etc/passwd'), isFalse);
        expect(
          isSafeHttpsUrl('https://alice:secret@cdn.example.org/pic.png'),
          isFalse,
        );
        expect(isSafeHttpsUrl('https:///pic.png'), isFalse);
        expect(isSafeHttpsUrl(''), isFalse);
      },
    );

    testWidgets(
      'foreign inline image URL paired with non-media attachment or unsafe preview image never creates Image.network',
      (tester) async {
        final bridge =
            WaddleBridge(
                events: const Stream.empty(),
                commandInvoker: (_, _) async => null,
              )
              ..acceptEvent({
                'topic': 'session',
                'data': {'jid': 'alice@waddle.social'},
              })
              ..acceptEvent({
                'topic': 'conversation',
                'data': {
                  'jid': 'stranger@other.chat',
                  'group': false,
                  'messages': [
                    {
                      'id': 'm1',
                      'from': 'stranger@other.chat/phone',
                      'authorJid': 'stranger@other.chat/phone',
                      'sender': 'Stranger',
                      'body': 'https://tracker.evil/pixel.png',
                      'files': [
                        {
                          'name': 'report.pdf',
                          'mimeType': 'application/pdf',
                          'url': 'https://files.other.chat/report.pdf',
                        },
                      ],
                      'linkPreviews': [
                        {
                          'url': 'https://other.chat/post',
                          'title': 'Post',
                          'imageUrl': 'http://insecure.evil/thumb.png',
                        },
                        {
                          'url': 'https://other.chat/post2',
                          'title': 'Post 2',
                          'imageUrl': 'https://user:pass@other.chat/thumb.png',
                        },
                      ],
                    },
                  ],
                },
              });
        addTearDown(bridge.dispose);

        await tester.pumpWidget(
          MaterialApp(
            home: ConversationScreen(
              bridge: bridge,
              jid: 'stranger@other.chat',
              title: 'Stranger',
              group: false,
            ),
          ),
        );
        await tester.pumpAndSettle();

        expect(find.byType(Image), findsNothing);
        expect(find.text('https://tracker.evil/pixel.png'), findsOneWidget);
        expect(find.text('report.pdf'), findsOneWidget);
      },
    );
  });
}
