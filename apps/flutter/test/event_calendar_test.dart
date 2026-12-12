// ignore: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:waddle_flutter/bridge.dart';
import 'package:waddle_flutter/features/calendar_editor.dart';
import 'package:waddle_flutter/features/calendar_occurrences.dart';
import 'package:waddle_flutter/features/calendar_subscription.dart';
import 'package:waddle_flutter/features/community.dart';

void main() {
  testWidgets(
    'the attendance filter uses this account’s RSVP and offers the series export',
    (tester) async {
      final date = calendarDayString(DateTime.now());
      final bridge =
          WaddleBridge(
            events: const Stream.empty(),
            commandInvoker: (_, _) async => [
              for (final item in {
                'Picnic': 'ACCEPTED',
                'Concert': 'TENTATIVE',
                'Meeting': 'DECLINED',
              }.entries)
                {
                  'id': item.key,
                  'uid': item.key,
                  'summary': item.key,
                  'dtstart': {'kind': 'date', 'date': date},
                  'icalendar': 'BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n',
                  'responses': {'alice@example.test': item.value},
                },
            ],
          )..acceptEvent({
            'topic': 'session',
            'data': {'jid': 'alice@example.test'},
          });
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(
          home: CommunityScreen(
            bridge: bridge,
            section: CommunitySection.events,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Going or maybe'));
      await tester.tap(find.text('Going or maybe'));
      await tester.pumpAndSettle();
      expect(find.text('Meeting'), findsNothing);
      await tester.ensureVisible(find.text('Concert'));
      await tester.tap(find.text('Concert'));
      await tester.pumpAndSettle();
      expect(find.text('Export event (.ics)'), findsOneWidget);
    },
  );
  testWidgets(
    'editing an occurrence sends its original date and just the changed fields',
    (tester) async {
      final date = calendarDayString(DateTime.now());
      final edits = <Map<String, dynamic>>[];
      final bridge = WaddleBridge(
        events: const Stream.empty(),
        commandInvoker: (method, args) async {
          switch (method) {
            case 'community.events':
              return [
                {
                  'id': 'one',
                  'uid': 'one',
                  'summary': 'Meet',
                  'organizer': 'xmpp:alice@example.test',
                  'dtstart': {'kind': 'date', 'date': date},
                  'rrule': {'freq': 'DAILY', 'count': 1},
                },
              ];
            case 'community.editEvent':
              edits.add(args);
              return null;
            default:
              throw StateError(method);
          }
        },
      );
      bridge.acceptEvent({
        'topic': 'session',
        'generation': 1,
        'data': {'jid': 'alice@example.test'},
      });
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(
          home: CommunityScreen(
            bridge: bridge,
            section: CommunitySection.events,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(find.text('Month agenda'), findsOneWidget);
      await tester.ensureVisible(find.text('Meet'));
      await tester.tap(find.text('Meet'));
      await tester.pumpAndSettle();
      await tester.drag(find.byType(ListView), const Offset(0, -450));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Edit occurrence'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Edit occurrence'));
      await tester.pumpAndSettle();
      await tester.enterText(find.widgetWithText(TextField, 'Meet'), 'Picnic');
      await tester.tap(find.text('Save event'));
      await tester.pumpAndSettle();
      expect(edits.single['occurrence'], {'kind': 'date', 'date': date});
      expect(edits.single['fields'], ['summary']);
      expect(edits.single['event']['summary'], 'Picnic');
    },
  );
  testWidgets(
    '7 days range toggle filters events across selected day and 7 days',
    (tester) async {
      final today = DateUtils.dateOnly(DateTime.now());
      final inFiveDays = today.add(const Duration(days: 5));
      final inTenDays = today.add(const Duration(days: 10));
      final bridge =
          WaddleBridge(
            events: const Stream.empty(),
            commandInvoker: (_, _) async => [
              {
                'id': 'today',
                'uid': 'today',
                'summary': 'Today Sync',
                'dtstart': {'kind': 'date', 'date': calendarDayString(today)},
              },
              {
                'id': 'five',
                'uid': 'five',
                'summary': 'Week Review',
                'dtstart': {
                  'kind': 'date',
                  'date': calendarDayString(inFiveDays),
                },
              },
              {
                'id': 'ten',
                'uid': 'ten',
                'summary': 'Later Planning',
                'dtstart': {
                  'kind': 'date',
                  'date': calendarDayString(inTenDays),
                },
              },
            ],
          )..acceptEvent({
            'topic': 'session',
            'data': {'jid': 'alice@example.test'},
          });
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(
          home: CommunityScreen(
            bridge: bridge,
            section: CommunitySection.events,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Selected day'));
      await tester.tap(find.text('Selected day'));
      await tester.pumpAndSettle();
      expect(find.text('Today Sync'), findsOneWidget);
      expect(find.text('Week Review'), findsNothing);
      expect(find.text('Later Planning'), findsNothing);

      await tester.ensureVisible(find.text('7 days'));
      await tester.tap(find.text('7 days'));
      await tester.pumpAndSettle();
      expect(find.text('Today Sync'), findsOneWidget);
      expect(find.text('Week Review'), findsOneWidget);
      expect(find.text('Later Planning'), findsNothing);
    },
  );
  testWidgets(
    'RFC 5122 uppercase/resource organizer matches and RSVP displays counts and inline error',
    (tester) async {
      final date = calendarDayString(DateTime.now());
      final bridge =
          WaddleBridge(
            events: const Stream.empty(),
            commandInvoker: (method, args) async {
              switch (method) {
                case 'community.events':
                  return [
                    {
                      'id': 'org-evt',
                      'uid': 'org-evt',
                      'summary': 'Standup',
                      'organizer': 'xmpp:ALICE@EXAMPLE.TEST/phone',
                      'dtstart': {'kind': 'date', 'date': date},
                      'responses': {
                        'alice@example.test': 'ACCEPTED',
                        'bob@example.test': 'TENTATIVE',
                        'carol@example.test': 'DECLINED',
                      },
                    },
                  ];
                case 'community.rsvp':
                  throw StateError('RSVP rejected by server');
                default:
                  throw StateError(method);
              }
            },
          )..acceptEvent({
            'topic': 'session',
            'data': {'jid': 'alice@example.test'},
          });
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(
          home: CommunityScreen(
            bridge: bridge,
            section: CommunitySection.events,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(
        find.textContaining('1 going · 1 maybe · 1 declined'),
        findsOneWidget,
      );
      await tester.ensureVisible(find.text('Standup'));
      await tester.tap(find.text('Standup'));
      await tester.pumpAndSettle();
      await tester.drag(find.byType(ListView), const Offset(0, -350));
      await tester.pumpAndSettle();
      expect(find.text('Edit event'), findsOneWidget);
      expect(find.text('Cancel event'), findsOneWidget);

      await tester.ensureVisible(find.text('Decline'));
      await tester.tap(find.text('Decline'));
      await tester.pumpAndSettle();
      expect(
        find.descendant(
          of: find.byType(ExpansionTile),
          matching: find.textContaining('RSVP rejected by server'),
        ),
        findsOneWidget,
      );
    },
  );
  testWidgets(
    'CalendarEditor defaults to 30 min on new events and applies duration presets',
    (tester) async {
      await tester.pumpWidget(const MaterialApp(home: CalendarEditor()));
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<ChoiceChip>(find.widgetWithText(ChoiceChip, '30 min'))
            .selected,
        isTrue,
      );
      expect(
        tester
            .widget<ChoiceChip>(find.widgetWithText(ChoiceChip, '1 hr'))
            .selected,
        isFalse,
      );
      await tester.ensureVisible(find.text('1 hr'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('1 hr'));
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<ChoiceChip>(find.widgetWithText(ChoiceChip, '1 hr'))
            .selected,
        isTrue,
      );

      Map<String, dynamic>? saved;
      final startTime = DateTime.utc(2026, 12, 10, 10);
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (context) => TextButton(
              onPressed: () async {
                saved = await showDialog<Map<String, dynamic>>(
                  context: context,
                  builder: (_) => CalendarEditor(
                    event: {
                      'summary': 'Sync',
                      'dtstart': {
                        'kind': 'date-time',
                        'ms': startTime.millisecondsSinceEpoch,
                      },
                    },
                  ),
                );
              },
              child: const Text('Open'),
            ),
          ),
        ),
      );
      await tester.tap(find.text('Open'));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('2 hr'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('2 hr'));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Save event'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Save event'));
      await tester.pumpAndSettle();
      expect(saved, isNotNull);
      final startMs = saved!['event']['dtstart']['ms'] as int;
      final endMs = saved!['event']['dtend']['ms'] as int;
      expect(endMs - startMs, const Duration(hours: 2).inMilliseconds);
    },
  );
  testWidgets(
    'CalendarSubscriptionMenu converts HTTP/HTTPS feeds to webcal URIs and opens external app',
    (tester) async {
      expect(
        CalendarSubscriptionMenu.toWebcalUri('https://cal.example/feed.ics'),
        Uri.parse('webcal://cal.example/feed.ics'),
      );
      expect(
        CalendarSubscriptionMenu.toWebcalUri('http://cal.example/feed.ics'),
        Uri.parse('webcal://cal.example/feed.ics'),
      );
      expect(
        CalendarSubscriptionMenu.toWebcalUri('webcal://cal.example/feed.ics'),
        Uri.parse('webcal://cal.example/feed.ics'),
      );
      expect(CalendarSubscriptionMenu.toWebcalUri('not a url'), isNull);
      expect(
        CalendarSubscriptionMenu.toWebcalUri('ftp://cal.example/f'),
        isNull,
      );

      final launched = <Uri>[];
      final bridge = WaddleBridge(
        events: const Stream.empty(),
        commandInvoker: (method, _) async {
          if (method == 'calendar.issueSubscription') {
            return {
              'status': 'available',
              'url': 'https://cal.example/private.ics',
            };
          }
          throw StateError(method);
        },
      );
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: CalendarSubscriptionMenu(
              bridge: bridge,
              launchExternal: (uri) async {
                launched.add(uri);
                return true;
              },
            ),
          ),
        ),
      );
      await tester.tap(find.byTooltip('Calendar subscription'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Copy private subscription link'));
      await tester.pumpAndSettle();
      expect(find.text('Open in calendar app'), findsOneWidget);
      await tester.tap(find.text('Open in calendar app'));
      await tester.pumpAndSettle();
      expect(launched, [Uri.parse('webcal://cal.example/private.ics')]);
    },
  );
  testWidgets(
    'canceling a single occurrence calls community.cancelEvent with occurrence',
    (tester) async {
      final date = calendarDayString(DateTime.now());
      final commands = <Map<String, dynamic>>[];
      final bridge =
          WaddleBridge(
            events: const Stream.empty(),
            commandInvoker: (method, args) async {
              if (method == 'community.events') {
                return [
                  {
                    'id': 'one',
                    'uid': 'one',
                    'summary': 'Meet',
                    'organizer': 'xmpp:alice@example.test',
                    'dtstart': {'kind': 'date', 'date': date},
                    'rrule': {'freq': 'DAILY', 'count': 2},
                  },
                ];
              }
              commands.add({'method': method, 'args': args});
              return null;
            },
          )..acceptEvent({
            'topic': 'session',
            'generation': 1,
            'data': {'jid': 'alice@example.test'},
          });
      addTearDown(bridge.dispose);
      await tester.pumpWidget(
        MaterialApp(
          home: CommunityScreen(
            bridge: bridge,
            section: CommunitySection.events,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Meet').first);
      await tester.tap(find.text('Meet').first);
      await tester.pumpAndSettle();
      await tester.drag(find.byType(ListView), const Offset(0, -450));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Cancel occurrence'));
      await tester.tap(find.text('Cancel occurrence'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Confirm cancellation'));
      await tester.pumpAndSettle();
      expect(commands, [
        {
          'method': 'community.cancelEvent',
          'args': {
            'id': 'one',
            'occurrence': {'kind': 'date', 'date': date},
          },
        },
      ]);
    },
  );
}
