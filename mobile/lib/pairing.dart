import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';

const networkTimeout = Duration(seconds: 12);

class PhoneError implements Exception {
  final String message;
  const PhoneError(this.message);
  @override
  String toString() => message;
}

String describeFailure(Object error) {
  if (error is PhoneError) return error.message;
  if (error is HandshakeException) {
    return 'The computer’s certificate changed or expired. Pair again from the computer.';
  }
  if (error is FormatException) {
    return 'Scan the QR code in Intendant → Access → Pair phone.';
  }
  return 'Couldn’t reach the computer. Check that it’s awake and on the same Wi-Fi or VPN.';
}

class Computer {
  final String ip, pin, fingerprint, label, p12, password;
  final int port;
  const Computer({
    required this.ip,
    required this.port,
    required this.pin,
    required this.fingerprint,
    required this.label,
    required this.p12,
    required this.password,
  });
  factory Computer.fromJson(Map<String, dynamic> m) => Computer(
    ip: m['ip'],
    port: m['port'],
    pin: m['pin'],
    fingerprint: m['fingerprint'],
    label: m['label'],
    p12: m['p12'],
    password: m['password'],
  );
  Map<String, dynamic> toJson() => {
    'ip': ip,
    'port': port,
    'pin': pin,
    'fingerprint': fingerprint,
    'label': label,
    'p12': p12,
    'password': password,
  };
  Uri get origin => Uri(scheme: 'https', host: ip, port: port);
  SecurityContext context() {
    final bytes = base64Decode(p12);
    return SecurityContext()
      ..useCertificateChainBytes(bytes, password: password)
      ..usePrivateKeyBytes(bytes, password: password);
  }
}

bool matchesPin(X509Certificate? cert, String pin) {
  final now = DateTime.now();
  return cert != null &&
      now.isAfter(cert.startValidity) &&
      now.isBefore(cert.endValidity) &&
      sha256.convert(cert.der).toString() == pin;
}

class Invite {
  final String ip, pin;
  final int port, pairingPort;
  final Uint8List secret;
  const Invite._(this.ip, this.pin, this.port, this.pairingPort, this.secret);
  factory Invite.parse(String input) {
    if (input.length > 1024) throw const FormatException();
    final m = jsonDecode(input);
    if (m is! Map ||
        m['v'] != 'intendant-phone-1' ||
        m['ip'] is! String ||
        m['sha256'] is! String ||
        !RegExp(r'^[0-9a-f]{64}$').hasMatch(m['sha256']) ||
        m['secret'] is! String ||
        ![m['port'], m['pair']].every((n) => n is int && n > 0 && n <= 65535)) {
      throw const FormatException();
    }
    final ip = InternetAddress.tryParse(m['ip']);
    final secret = base64Decode(m['secret']);
    if (ip == null ||
        ip.isLoopback ||
        ip.isMulticast ||
        ip.address.contains('%') ||
        ip.rawAddress.every((b) => b == 0) ||
        secret.length != 32) {
      throw const FormatException();
    }
    return Invite._(ip.address, m['sha256'], m['port'], m['pair'], secret);
  }
}

class Pairing {
  final Invite invite;
  SecureSocket? _socket;
  bool _closed = false;
  Pairing(this.invite);

  void close() {
    _closed = true;
    _socket?.destroy();
  }

  Future<Computer> connect(
    void Function(String code) showCode,
    Future<void> Function(Computer) save,
  ) async {
    final socket = await SecureSocket.connect(
      invite.ip,
      invite.pairingPort,
      timeout: networkTimeout,
      context: SecurityContext(),
      onBadCertificate: (cert) => matchesPin(cert, invite.pin),
    );
    _socket = socket;
    try {
      if (_closed || !matchesPin(socket.peerCertificate, invite.pin)) {
        throw const PhoneError('Computer identity changed. Scan a new code.');
      }
      final bytes = StreamIterator<int>(socket.expand((chunk) => chunk));
      Future<Uint8List> read(int count) async {
        final result = Uint8List(count);
        for (int i = 0; i < count; i++) {
          if (!await bytes.moveNext()) {
            throw const PhoneError(
              'Pairing ended. Scan a new code on the computer.',
            );
          }
          result[i] = bytes.current;
        }
        return result;
      }

      socket.add(invite.secret);
      await socket.flush();
      final code = ascii.decode(await read(6).timeout(networkTimeout));
      if (!RegExp(r'^\d{6}$').hasMatch(code)) throw const FormatException();
      showCode(code);
      final header = await read(4).timeout(const Duration(seconds: 125));
      final length = ByteData.sublistView(header).getUint32(0);
      if (length > 65536) throw const FormatException();
      final data = jsonDecode(
        utf8.decode(await read(length).timeout(networkTimeout)),
      );
      final name = (data['label'] as String).trim();
      final computer = Computer(
        ip: invite.ip,
        pin: invite.pin,
        port: invite.port,
        fingerprint: data['fingerprint'],
        label: name.isEmpty ? invite.ip : name,
        password: data['password'],
        p12: data['p12'],
      );
      if (!RegExp(r'^[0-9a-f]{64}$').hasMatch(computer.fingerprint)) {
        throw const FormatException();
      }
      computer.context(); // Ensure the platform can load this identity before granting.
      if (_closed) throw const PhoneError('Pairing cancelled.');
      await save(computer);
      socket.add([1]);
      await socket.flush();
      if ((await read(1).timeout(networkTimeout)).single != 1) {
        throw const PhoneError('The computer couldn’t activate this pairing.');
      }
      return computer;
    } finally {
      close();
    }
  }
}

HttpClient pinnedClient(Computer computer) {
  final context = computer.context();
  final client = HttpClient();
  client.findProxy = (_) => 'DIRECT';
  client
    ..autoUncompress = false
    ..connectionTimeout = networkTimeout
    ..connectionFactory = (url, _, _) async {
      if (url.scheme != 'https' ||
          url.host != computer.ip ||
          url.port != computer.port) {
        throw const PhoneError('Unexpected destination.');
      }
      // The client speaks HTTP over an already-verified SecureSocket. An
      // empty trust store and a post-handshake pin check cover every dial,
      // including a server that the OS would otherwise trust.
      final socket = await SecureSocket.connect(
        computer.ip,
        computer.port,
        context: context,
        timeout: networkTimeout,
        onBadCertificate: (cert) => matchesPin(cert, computer.pin),
      );
      if (!matchesPin(socket.peerCertificate, computer.pin)) {
        socket.destroy();
        throw const PhoneError('Computer identity changed. Pair again.');
      }
      return ConnectionTask.fromSocket(
        Future<Socket>.value(socket),
        socket.destroy,
      );
    };
  return client;
}

Future<dynamic> readJson(HttpClient client, Uri url) async {
  final request = await client.getUrl(url);
  request.followRedirects = false;
  request.headers.set('accept-encoding', 'identity');
  final response = await request.close().timeout(networkTimeout);
  if (response.statusCode != 200) {
    await response.drain<void>().timeout(networkTimeout);
    throw const PhoneError(
      'Request refused. Check access in People & Devices.',
    );
  }
  final bytes = BytesBuilder(copy: false);
  await for (final chunk in response.timeout(networkTimeout)) {
    if (bytes.length + chunk.length > 12 * 1024 * 1024) {
      throw const PhoneError('Response too large. Open the full dashboard.');
    }
    bytes.add(chunk);
  }
  return jsonDecode(utf8.decode(bytes.takeBytes()));
}

Future<void> checkOwner(HttpClient client, Computer computer) async {
  final body = await readJson(
    client,
    computer.origin.replace(path: '/api/dashboard/targets'),
  );
  if (body is! Map ||
      body['targets'] is! List ||
      !(body['targets'] as List).any(
        (t) =>
            t['local'] == true &&
            t['auth'] == 'browser_mtls_cert' &&
            t['effective_role'] == 'root',
      )) {
    throw const PhoneError(
      'This phone no longer has owner access. Check People & Devices.',
    );
  }
}
