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
  return 'Couldn’t reach the computer. Check that it’s awake and connected to the network.';
}

/// Received over the pinned pairing socket, never accepted from a public URL.
/// DNS and the relay can route bytes but cannot change the pinned identity.
class ConnectRoute {
  final String host, serverName;
  final int port;
  const ConnectRoute._(this.host, this.port, this.serverName);
  static ConnectRoute? parse(Object? data) {
    if (data == null) return null;
    if (data is! Map ||
        data['host'] is! String ||
        data['port'] is! int ||
        data['server_name'] is! String) {
      throw const FormatException();
    }
    final host = data['host'] as String;
    final name = data['server_name'] as String;
    final port = data['port'] as int;
    if (host.isEmpty ||
        host.length > 253 ||
        name.length > 253 ||
        !(InternetAddress.tryParse(host) != null ||
            RegExp(r'^[a-zA-Z0-9.-]+$').hasMatch(host)) ||
        !RegExp(r'^d-[0-9a-f]{20}\.[a-z0-9.-]+$').hasMatch(name) ||
        port < 1 ||
        port > 65535) {
      throw const FormatException();
    }
    return ConnectRoute._(host, port, name);
  }

  Map<String, dynamic> toJson() => {
    'host': host,
    'port': port,
    'server_name': serverName,
  };
}

class Computer {
  final String ip, pin, fingerprint, label, p12, password;
  final int port;
  final ConnectRoute? relay;
  const Computer({
    this.relay,
    required this.ip,
    required this.port,
    required this.pin,
    required this.fingerprint,
    required this.label,
    required this.p12,
    required this.password,
  });
  factory Computer.fromJson(Map<String, dynamic> m) => Computer(
    relay: ConnectRoute.parse(m['relay']),
    ip: m['ip'],
    port: m['port'],
    pin: m['pin'],
    fingerprint: m['fingerprint'],
    label: m['label'],
    p12: m['p12'],
    password: m['password'],
  );
  Map<String, dynamic> toJson() => {
    if (relay != null) 'relay': relay!.toJson(),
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
  final ConnectRoute? relay;
  const Invite._(
    this.ip,
    this.pin,
    this.port,
    this.pairingPort,
    this.secret,
    this.relay,
  );
  factory Invite.parse(String input) {
    if (input.length > 1024) throw const FormatException();
    final m = jsonDecode(input);
    if (m is! Map ||
        !const {'intendant-phone-1', 'intendant-phone-2'}.contains(m['v']) ||
        m['ip'] is! String ||
        m['sha256'] is! String ||
        !RegExp(r'^[0-9a-f]{64}$').hasMatch(m['sha256']) ||
        m['secret'] is! String ||
        m['port'] is! int ||
        m['port'] < 1 ||
        m['port'] > 65535 ||
        m['pair'] is! int) {
      throw const FormatException();
    }
    final remote = m['v'] == 'intendant-phone-2';
    final relay = ConnectRoute.parse(m['relay']);
    final pair = m['pair'] as int;
    if (remote
        ? relay == null || pair != 0
        : relay != null || pair < 1 || pair > 65535) {
      throw const FormatException();
    }
    final ip = InternetAddress.tryParse(m['ip']);
    final secret = base64Decode(m['secret']);
    if (ip == null ||
        (!remote && ip.isLoopback) ||
        ip.isMulticast ||
        ip.address.contains('%') ||
        (!remote && ip.rawAddress.every((b) => b == 0)) ||
        secret.length != 32) {
      throw const FormatException();
    }
    return Invite._(ip.address, m['sha256'], m['port'], pair, secret, relay);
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
    final route = invite.relay;
    final socket = route == null
        ? await SecureSocket.connect(
            invite.ip,
            invite.pairingPort,
            timeout: networkTimeout,
            context: SecurityContext(),
            onBadCertificate: (cert) => matchesPin(cert, invite.pin),
          )
        : await _viaConnect(route, SecurityContext(), invite.pin);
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
        relay: ConnectRoute.parse(data['relay']),
        ip: invite.ip,
        pin: invite.pin,
        port: invite.port,
        fingerprint: data['fingerprint'],
        label: name.isEmpty ? invite.ip : name,
        password: data['password'],
        p12: data['p12'],
      );
      if (route != null &&
          (route.host != computer.relay?.host ||
              route.port != computer.relay?.port ||
              route.serverName != computer.relay?.serverName)) {
        throw const PhoneError('The Connect address changed. Scan a new code.');
      }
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

const _phoneProtocol = 'intendant-phone/1';

Future<SecureSocket> _viaConnect(
  ConnectRoute dest,
  SecurityContext context,
  String pin,
) async {
  final tcp = await Socket.connect(
    dest.host,
    dest.port,
    timeout: const Duration(seconds: 3),
  );
  try {
    final secure = await SecureSocket.secure(
      tcp,
      host: dest.serverName,
      context: context,
      supportedProtocols: const [_phoneProtocol],
      onBadCertificate: (cert) => matchesPin(cert, pin),
    ).timeout(const Duration(seconds: 5));
    if (secure.selectedProtocol != _phoneProtocol ||
        !matchesPin(secure.peerCertificate, pin)) {
      secure.destroy();
      throw const PhoneError('The relay didn’t reach the paired computer.');
    }
    return secure;
  } catch (_) {
    tcp.destroy();
    rethrow;
  }
}

/// Both the native screens and the optional full dashboard use the same
/// dialer. The fallback happens during connection establishment, before
/// any request body or WebSocket frame has been written.
HttpClient pinnedClient(Computer computer, {void Function(bool)? onRoute}) {
  final context = computer.context();
  final route = computer.relay;
  bool preferRelay = false;

  Future<SecureSocket> direct() => SecureSocket.connect(
    computer.ip,
    computer.port,
    context: context,
    timeout: route == null ? networkTimeout : const Duration(seconds: 3),
    onBadCertificate: (cert) => matchesPin(cert, computer.pin),
  );

  Future<SecureSocket> dial() async {
    // Several background HTTP reads may start together. Each has a local
    // attempt order and may try the other route only once.
    final first = preferRelay;
    Future<SecureSocket> attempt(bool useRelay) async {
      final socket = useRelay
          ? await _viaConnect(route!, computer.context(), computer.pin)
          : await direct();
      if (!matchesPin(socket.peerCertificate, computer.pin)) {
        socket.destroy();
        throw const PhoneError('Computer identity changed. Pair again.');
      }
      preferRelay = useRelay;
      onRoute?.call(useRelay);
      return socket;
    }

    if (route == null) return attempt(false);
    final address = InternetAddress(computer.ip);
    if (address.isLoopback || address.rawAddress.every((b) => b == 0)) {
      return attempt(true);
    }
    try {
      return await attempt(first);
    } on SocketException {
      return attempt(!first);
    } on TimeoutException {
      return attempt(!first);
    }
  }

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
      final socket = await dial();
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
  return decodeJsonResponse(response);
}

Future<dynamic> decodeJsonResponse(HttpClientResponse response) async {
  if (response.statusCode < 200 || response.statusCode >= 300) {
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
