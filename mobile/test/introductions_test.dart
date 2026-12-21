import 'dart:convert';
import 'dart:ui' show Size;

import 'package:flutter_test/flutter_test.dart';
import 'package:intendant/introductions.dart';
import 'package:intendant/main.dart';
import 'package:intendant/pairing.dart';
import 'package:intendant/remote.dart';

class TestHelper extends Remote {
  TestHelper(this.list)
    : super(
        const Computer(
          ip: '192.0.2.10',
          port: 8765,
          pin: 'helper',
          fingerprint: 'test',
          label: 'Home Mac',
          p12: '',
          password: '',
        ),
      );
  final Json list;
  Json? selection;
  @override
  Future<Json> get(String path, [Map<String, String> query = const {}]) async {
    expect(path, '/api/peers');
    return list;
  }

  @override
  Future<Json> post(String path, Json body) async {
    expect(path, '/api/access/phone/introduction');
    selection = body;
    throw const PhoneError('Invitation expired.');
  }
}

void main() {
  final pin = 'a' * 64;
  final item = {
    'peer_id': 'test',
    'address': 'intendant-address-v1:$pin@https://qa.example:8765',
  };
  final reply = {
    'peers': [
      {
        'id': 'test',
        'label': 'QA',
        'connection_state': {'state': 'connected'},
      },
    ],
    'introductions': [
      item,
      item,
      {'peer_id': 'test', 'address': 'https://qa.example'},
      {...item, 'peer_id': 'offline'},
    ],
  };
  test('Only connected, new, pinned computers appear once', () {
    expect(
      Introduction.read(reply, {}).single.origin,
      'https://qa.example:8765',
    );
    expect(Introduction.read(reply, {pin}), isEmpty);
    expect(Introduction.read({}, {}), isEmpty);
  });
  testWidgets('On a small phone only the selected peer receives a request', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(320, 640);
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final remote = TestHelper(reply);
    addTearDown(remote.dispose);
    await tester.pumpWidget(Intendant(home: Introductions(helpers: [remote])));
    await tester.tap(find.text('Home Mac'));
    await tester.pumpAndSettle();
    expect(remote.selection, isNull);
    await tester.ensureVisible(find.text('QA'));
    await tester.tap(find.text('QA'));
    await tester.pumpAndSettle();
    expect(remote.selection, item);
    expect(find.textContaining('No matching invitation'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  test('An offer must match the selected computer', () {
    final contact = Introduction.read(reply, {}).single;
    Map<String, dynamic> response(String value) => {
      'invitation': jsonEncode({
        'v': 'intendant-phone-1',
        'sha256': value,
        'ip': '192.0.2.1',
        'port': 8765,
        'pair': 8766,
        'secret': base64Encode(List.filled(32, 0)),
      }),
    };
    expect(contact.verify(response(pin)).pin, pin);
    expect(
      () => contact.verify(response('b' * 64)),
      throwsA(isA<PhoneError>()),
    );
  });
}
