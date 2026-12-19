import 'dart:convert';
import 'dart:ui' show Size;

import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:intendant/main.dart';
import 'package:intendant/pairing.dart';
import 'package:intendant/remote.dart';
import 'package:intendant/settings.dart';

void main() {
  test('relay access is optional, typed and bound to a fleet destination', () {
    expect(ConnectRoute.parse(null), isNull);
    final route = {
      'host': 'relay.example.test',
      'port': 8443,
      'server_name': 'd-0123456789abcdef0123.fleet.example.test',
    };
    expect(ConnectRoute.parse(route)!.toJson(), route);
    for (final bad in [
      {'port': 0},
      {'port': 65536},
      {'host': 'user@other'},
      {'server_name': 'example.org'},
    ]) {
      expect(
        () => ConnectRoute.parse({...route, ...bad}),
        throwsFormatException,
      );
    }
  });
  test('open only HTTPS links for the active agent in the system browser', () {
    expect(
      providerLink('codex', 'https://auth.openai.com/codex/device'),
      isNotNull,
    );
    expect(
      providerLink('kimi', 'https://www.kimi.com/code/authorize_device'),
      isNotNull,
    );
    expect(
      providerLink('claude', 'https://claude.ai/oauth/authorize'),
      isNotNull,
    );
    for (final link in [
      'http://auth.openai.com',
      'https://auth.openai.com.example',
      'https://user@auth.openai.com',
      'https://auth.openai.com:8080',
      'https://claude.ai/oauth/authorize',
      'intendant://backend/',
      'http://127.0.0.1',
    ]) {
      expect(providerLink('codex', link), isNull);
    }
  });
  test('host backpressure is visible until the queue drains', () {
    final state = RemoteState();
    state.event({
      'event': 'capacity_state',
      'view': {'queued': 2, 'admissions_deferred': true},
    });
    expect(state.banner, contains('2 tasks'));
    state.event({
      'event': 'capacity_state',
      'view': {'queued': 0, 'admissions_deferred': false},
    });
    expect(state.banner, isNull);
  });

  test('resident logs are hidden and replayed approvals never become live', () {
    final state = RemoteState()
      ..catalog([
        {'session_id': 'host', 'role': 'resident'},
        {'session_id': 'task', 'source': 'intendant'},
      ]);
    expect(state.sessions.keys, ['task']);
    final s = state.sessions['task']!;
    s.replay({'event': 'approval_required', 'command': 'echo', 'id': 1});
    s.replay({'event': 'model_response', 'summary': 'Completed'});
    expect(s.lines.single.text, 'Completed');
    expect(state.pending, isEmpty);
  });
  testWidgets('onboarding fits a small phone and names the host action', (
    tester,
  ) async {
    FlutterSecureStorage.setMockInitialValues({});
    tester.view.physicalSize = const Size(640, 1136);
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await tester.pumpWidget(const Intendant());
    await tester.pumpAndSettle();
    expect(find.text('Scan QR code'), findsOneWidget);
    expect(find.textContaining('Access → Pair phone'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  test('a QR must contain an explicit address, short-lived secret and pin', () {
    final qr = {
      'v': 'intendant-phone-1',
      'ip': '192.168.0.1',
      'port': 8765,
      'pair': 18099,
      'sha256': 'a' * 64,
      'secret': base64Encode(List.filled(32, 1)),
    };
    expect(Invite.parse(jsonEncode(qr)).port, 8765);
    final remote = {
      ...qr,
      'v': 'intendant-phone-2',
      'ip': '127.0.0.1',
      'pair': 0,
      'relay': {
        'host': 'phone.example.test',
        'server_name': 'd-0123456789abcdef0123.fleet.example.test',
        'port': 8443,
      },
    };
    expect(Invite.parse(jsonEncode(remote)).relay!.host, 'phone.example.test');
    for (final invalid in [
      {'pair': 8765},
      {'relay': null},
      {'v': 'intendant-phone-1'},
    ]) {
      expect(
        () => Invite.parse(jsonEncode({...remote, ...invalid})),
        throwsFormatException,
      );
    }
    for (final invalid in [
      {'ip': '127.0.0.1'},
      {'ip': 'wrong.invalid'},
      {'port': 0},
      {'pair': 65536},
      {'secret': 'bad'},
      {'v': 'other'},
      {'sha256': 'abc'},
    ]) {
      expect(
        () => Invite.parse(jsonEncode({...qr, ...invalid})),
        throwsFormatException,
      );
    }
  });

  test('live, archived and interrupted sessions use explicit targets', () {
    final state = RemoteState()
      ..catalog([
        {
          'session_id': 'abc',
          'task': 'Fix',
          'backend_session_id': 'old',
          'source': 'codex',
        },
      ]);
    final s = state.sessions['abc']!;
    expect(s.message('hello')['resume_id'], 'old');
    state.event({'event': 'session_started', 'session_id': 'abc'});
    expect(s.message('hello')['action'], 'start_task');
    expect(s.message('hello', steer: true)['session_id'], 'abc');
    state.event({
      'event': 'model_response_delta',
      'session_id': 'abc',
      'text': 'In ',
    });
    state.event({
      'event': 'model_response_delta',
      'session_id': 'abc',
      'text': 'sync',
    });
    state.event({'event': 'model_response', 'session_id': 'abc'});
    expect(s.lines.single.text, 'In sync');
    state.event({'event': 'session_ended', 'session_id': 'abc'});
    expect(() => s.message('hello', steer: true), throwsA(isA<PhoneError>()));
  });

  test('approvals never survive disconnect or cross computers or sessions', () {
    final first = RemoteState(), second = RemoteState();
    final event = {
      'event': 'approval_required',
      'id': 3,
      'session_id': 'x',
      'command': 'echo hi',
    };
    first.event(event);
    second.event(event);
    final item = first.pending[3]!;
    expect(() => second.respond(item, true), throwsA(isA<PhoneError>()));
    expect(first.respond(item, false), {
      'action': 'deny',
      'session_id': 'x',
      'id': 3,
    });
    first.event({'event': 'approval_resolved', 'id': 3, 'session_id': 'y'});
    expect(first.pending[3], item);
    first.disconnected();
    first.event(event);
    expect(() => first.respond(item, true), throwsA(isA<PhoneError>()));
    expect(second.pending, hasLength(1));
    second.event({'event': 'approval_resolved', 'id': 3, 'session_id': 'x'});
    expect(second.pending, isEmpty);
  });
}
