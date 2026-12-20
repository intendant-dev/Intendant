import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:intendant/main.dart';
import 'package:intendant/pairing.dart';
import 'package:intendant/remote.dart';
import 'package:intendant/sessions.dart';
import 'package:intendant/settings.dart';
import 'package:intendant/tools.dart';

class SampleRemote extends Remote {
  SampleRemote()
    : super(
        const Computer(
          ip: '192.0.2.7',
          port: 8765,
          pin: 'fixture',
          fingerprint: 'example',
          label: 'Studio Mac',
          p12: '',
          password: '',
        ),
      ) {
    viaConnect = true;
    state.catalog([
      for (final row in const [
        ('layout', 'Polish the editor toolbar', 'agy', 'workbench'),
        ('build', 'Fix the Android build', 'codex', 'intendant'),
        ('tests', 'Review the release notes', 'claude-code', 'intendant'),
        ('nav', 'Simplify project navigation', 'pi', 'workbench'),
        ('apis', 'Update the client library', 'kimi', 'studio'),
      ])
        {
          'session_id': row.$1,
          'name': row.$2,
          'source': row.$3,
          'project_root': '/Projects/${row.$4}',
          'prompt_tokens': 4900,
          'completion_tokens': 720,
        },
    ]);
    state.event({'event': 'turn_started', 'session_id': 'layout'});
    state.event({
      'event': 'approval_required',
      'id': 42,
      'session_id': 'build',
      'command': 'flutter test test/editor_test.dart',
    });
  }

  @override
  bool get connected => true;
  final sent = <Json>[];
  @override
  void send(Json message) => sent.add(message);

  @override
  Future<Json> get(String path, [Map<String, String> query = const {}]) async =>
      switch (path) {
        '/api/external-agents' => {
          'external_agents': [
            for (final id in ['agy', 'codex', 'claude-code', 'pi', 'kimi'])
              <String, dynamic>{
                'id': id,
                'installed': true,
                'local_login': id != 'kimi',
              },
          ],
        },
        '/api/agy-auth/status' => {'phase': 'idle', 'logged_in': true},
        '/api/agenda' => {
          'counts': {'open': 3, 'done': 8},
          'items': [
            for (final title in [
              'Review the mobile layout',
              'Check the Android build',
              'Prepare release notes',
            ])
              <String, dynamic>{
                'id': title,
                'kind': 'task',
                'title': title,
                'completable': false,
                'status': 'open',
                'blocked': false,
              },
          ],
        },
        '/api/fs/list' => {
          'entries': [
            <String, dynamic>{
              'name': 'src',
              'path': '/Projects/src',
              'is_dir': true,
            },
          ],
          'path': query['path'] == '' ? '/Projects' : query['path'],
          'parent': '/',
        },
        _ => {},
      };
}

void main() {
  test('Antigravity requires the Google authorization endpoint and a single trusted return address', () {
    const url =
        'https://accounts.google.com/o/oauth2/auth?client_id=sample&state=abc&code_challenge=123&code_challenge_method=S256&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code';
    expect(providerLink('agy', url), isNotNull);
    for (final invalid in [
      url.replaceAll('accounts.google.com', 'evil.example'),
      url.replaceAll('antigravity.google', 'evil.example'),
      '$url&redirect_uri=https://evil.example',
    ]) {
      expect(providerLink('agy', invalid), isNull);
    }
    expect(modelField('agy'), 'agy_model');
  });

  test('question choices, skipping and stale responses stay session-bound', () {
    final state = RemoteState();
    state.event({
      'event': 'user_question',
      'session_id': 'a',
      'id': 13,
      'questions': [
        <String, dynamic>{'question': 'Which?', 'multi_select': true},
      ],
    });
    final item = state.pending[13]!;
    final response = state.respond(
      item,
      true,
      answers: {'Which?': 'A, B'},
      selections: {
        'Which?': ['A, B'],
      },
    );
    expect(response['selections'], {
      'Which?': ['A, B'],
    });
    expect(state.respond(item, false)['action'], 'skip');
    state.disconnected();
    expect(() => state.respond(item, false), throwsA(isA<PhoneError>()));
  });

  for (final width in [320, 390, 430]) {
    testWidgets('Phone workspace at $width px', (t) async {
      t.view.devicePixelRatio = 1;
      t.view.physicalSize = Size(width.toDouble(), width == 320 ? 640 : 844);
      addTearDown(t.view.resetPhysicalSize);
      addTearDown(t.view.resetDevicePixelRatio);
      final remote = SampleRemote();
      addTearDown(remote.dispose);
      await t.pumpWidget(Intendant(home: Sessions(remote)));
      await t.pumpAndSettle();
      expect(find.text('Studio Mac'), findsOneWidget);
      expect(find.text('Review'), findsOneWidget);
      for (final tab in ['Sessions', 'Agenda', 'Tools', 'Settings']) {
        await t.tap(find.text(tab).last);
        await t.pumpAndSettle();
        expect(t.takeException(), isNull, reason: tab);
        if (tab == 'Agenda') {
          final done = t.widget<IconButton>(
            find
                .byWidgetPredicate(
                  (w) => w is IconButton && w.tooltip == 'Complete task',
                )
                .first,
          );
          expect(done.onPressed, isNotNull);
        }
      }
      expect(find.text('Antigravity'), findsOneWidget);
      expect(find.text('Signed in'), findsOneWidget);
      expect(find.text('Pi'), findsOneWidget);
      await t.tap(find.text('Home').last);
      await t.pumpAndSettle();
      await t.scrollUntilVisible(
        find.text('Files'),
        140,
        scrollable: find
            .descendant(
              of: find.byKey(const PageStorageKey('home')),
              matching: find.byType(Scrollable),
            )
            .first,
      );
      await t.pumpAndSettle();
      await t.tap(find.text('Files').first);
      await t.pumpAndSettle();
      expect(find.byType(FilesPage), findsOneWidget);
      expect(find.text('src'), findsOneWidget);
      await t.pageBack();
      await t.pumpAndSettle();
      await t.scrollUntilVisible(
        find.text('New task'),
        -140,
        scrollable: find
            .descendant(
              of: find.byKey(const PageStorageKey('home')),
              matching: find.byType(Scrollable),
            )
            .first,
      );
      await t.pumpAndSettle();
      await t.tap(find.text('New task'));
      await t.pumpAndSettle();
      await t.tap(find.text('Computer default').first);
      await t.pumpAndSettle();
      await t.tap(find.text('Antigravity').last);
      await t.pumpAndSettle();
      expect(find.text('Use Antigravity default'), findsOneWidget);
      expect(remote.sent, isEmpty);
    });
  }
}
