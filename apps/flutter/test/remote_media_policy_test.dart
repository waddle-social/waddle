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

    test('maps muc and spaces service hosts to their server', () {
      expect(MediaHost('muc.waddle.social').server.canonical, 'waddle.social');
      expect(
        MediaHost('spaces.waddle.social').server.canonical,
        'waddle.social',
      );
      expect(MediaHost('waddle.social').server.canonical, 'waddle.social');
      expect(MediaHost('muc.').server.canonical, 'muc.');
    });
  });

  group('RemoteMediaPolicy', () {
    test('loads media by default for any server, room, or direct chat', () {
      final policy = RemoteMediaPolicy();
      for (final jid in [
        'lounge@muc.foreign.chat',
        'general@muc.waddle.social',
        'carol@fediverse.test',
      ]) {
        expect(policy.decision(conversationJid: jid).isAllowed, isTrue);
      }
    });

    test('withholds media when the server is turned off', () {
      final policy = RemoteMediaPolicy(disabledServers: ['Foreign.chat.']);
      final room = policy.decision(conversationJid: 'lounge@muc.foreign.chat');
      expect(room.isAllowed, isFalse);
      expect(room.host?.canonical, 'foreign.chat');
      expect(
        policy.decision(conversationJid: 'carol@foreign.chat').isAllowed,
        isFalse,
      );
      expect(
        policy.decision(conversationJid: 'general@muc.waddle.social').isAllowed,
        isTrue,
      );
    });

    test('withholds media when the channel is turned off', () {
      final policy = RemoteMediaPolicy(
        disabledConversations: ['General@muc.waddle.social'],
      );
      expect(
        policy
            .decision(conversationJid: 'general@muc.waddle.social/nick')
            .isAllowed,
        isFalse,
      );
      expect(
        policy.decision(conversationJid: 'random@muc.waddle.social').isAllowed,
        isTrue,
      );
    });

    test('allows unedited local echo but not edited echo when disabled', () {
      final policy = RemoteMediaPolicy(disabledServers: ['waddle.social']);
      expect(
        policy
            .decision(
              conversationJid: 'general@muc.waddle.social',
              isLocalEcho: true,
            )
            .isAllowed,
        isTrue,
      );
      expect(
        policy
            .decision(
              conversationJid: 'general@muc.waddle.social',
              isLocalEcho: true,
              isEdited: true,
            )
            .isAllowed,
        isFalse,
      );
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

        consent.clear();
        expect(consent.isAllowed('room@muc.other', msg1, d1), isFalse);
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
      'inline image URL from a disabled server paired with non-media attachment or unsafe preview image never creates Image.network',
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
                'topic': 'preferences',
                'data': {
                  'mediaDisabledServers': ['other.chat'],
                  'mediaDisabledConversations': <String>[],
                },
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
