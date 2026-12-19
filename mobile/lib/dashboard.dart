import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:math';

import 'package:intendant/pairing.dart';

String _nonce() {
  final random = Random.secure();
  return base64Url.encode(List.generate(32, (_) => random.nextInt(256)));
}

/// Platform WebViews differ on client certificates for WSS. Keep both HTTP
/// and WebSockets in the same pinned, native mTLS client. Only this app's
/// WebView gets the one-use bootstrap header, never the phone identity.
class Dashboard {
  final Computer computer;
  final HttpClient _client;
  final _sockets = <WebSocket>{};
  final _key = _nonce();
  String? _bootstrap = _nonce();
  HttpServer? _server;
  late final Uri origin;
  bool _closed = false;
  Map<String, String> get initialHeaders => {'x-intendant-launch': _bootstrap!};

  Dashboard(this.computer) : _client = pinnedClient(computer);

  Uri _upstream(Uri route) => Uri(
    scheme: 'https',
    host: computer.ip,
    port: computer.port,
    path: route.path,
    query: route.hasQuery ? route.query : null,
  );

  Future<void> open() async {
    await checkOwner(_client, computer);
    final server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    if (_closed) {
      await server.close(force: true);
      throw const PhoneError('Disconnected.');
    }
    _server = server;
    origin = Uri(
      scheme: 'http',
      host: server.address.address,
      port: server.port,
      path: '/',
    );
    server.listen(_serve, onError: (Object _) => close());
  }

  void close() {
    _closed = true;
    _bootstrap = null;
    _server?.close(force: true);
    _client.close(force: true);
    for (final socket in _sockets.toList()) {
      unawaited(socket.close());
    }
  }

  Future<void> _serve(HttpRequest request) async {
    final out = request.response;
    try {
      final headers = request.headers;
      final source = headers.value('origin');
      final route = request.uri;
      final launch =
          _bootstrap != null &&
          request.method == 'GET' &&
          route.toString() == '/' &&
          headers.value('x-intendant-launch') == _bootstrap;
      if (_closed ||
          headers.value('host') != origin.authority ||
          route.hasAuthority ||
          route.hasScheme ||
          !route.path.startsWith('/') ||
          (source != null && source != origin.origin) ||
          (!launch &&
              !request.cookies.any(
                (c) => c.name == 'intendant_session' && c.value == _key,
              )) ||
          headers.value('sec-fetch-site') == 'cross-site' ||
          headers.value('service-worker') != null ||
          route.path == '/sw.js' ||
          !const {
            'GET',
            'HEAD',
            'POST',
            'PUT',
            'PATCH',
            'DELETE',
            'OPTIONS',
          }.contains(request.method)) {
        out.statusCode = HttpStatus.forbidden;
        await out.close();
        return;
      }
      if (launch) {
        _bootstrap = null;
        out.cookies.add(
          Cookie('intendant_session', _key)
            ..path = '/'
            ..httpOnly = true
            ..sameSite = SameSite.strict,
        );
      }
      if (WebSocketTransformer.isUpgradeRequest(request)) {
        if (source != origin.origin) {
          out.statusCode = HttpStatus.forbidden;
          await out.close();
          return;
        }
        await _upgrade(request);
        return;
      }
      final remote = await _client.openUrl(request.method, _upstream(route));
      remote.followRedirects = false;
      headers.forEach((key, values) {
        if (!_skip.contains(key) &&
            !key.startsWith('sec-') &&
            !key.startsWith('proxy-')) {
          remote.headers.set(key, values);
        }
      });
      if (source != null) remote.headers.set('origin', computer.origin.origin);
      if (request.contentLength >= 0) {
        remote.contentLength = request.contentLength;
      }
      await remote.addStream(request);
      final result = await remote.close().timeout(const Duration(seconds: 90));
      out.statusCode = result.statusCode;
      result.headers.forEach((key, values) {
        if (!_skip.contains(key) && !key.startsWith('access-control-')) {
          out.headers.set(key, values);
        }
      });
      out.headers.set('cache-control', 'no-store');
      out.headers.set('referrer-policy', 'no-referrer');
      out.headers.set('x-frame-options', 'DENY');
      if (result.contentLength >= 0) out.contentLength = result.contentLength;
      await out.addStream(result);
      await out.close();
    } catch (_) {
      try {
        out.statusCode = HttpStatus.badGateway;
        await out.close();
      } catch (_) {
        // A cancelled navigation or upgraded socket has no HTTP response.
      }
    }
  }

  static const _skip = {
    'connection',
    'keep-alive',
    'transfer-encoding',
    'te',
    'upgrade',
    'trailer',
    'content-length',
    'host',
    'cookie',
    'set-cookie',
    'authorization',
    'referer',
    'x-intendant-loopback-token',
    'x-intendant-launch',
    'origin',
    'location',
    'refresh',
    'proxy-authorization',
    'proxy-authenticate',
    'forwarded',
    'via',
  };

  Future<void> _upgrade(HttpRequest request) async {
    final url = _upstream(request.uri).replace(scheme: 'wss');
    final remote = await WebSocket.connect(
      url.toString(),
      customClient: _client,
      headers: {'Origin': computer.origin.origin},
    );
    _sockets.add(remote);
    WebSocket? local;
    try {
      if (_closed) return;
      final web = await WebSocketTransformer.upgrade(request);
      local = web;
      _sockets.add(web);
      if (_closed) return;
      await Future.any([web.forEach(remote.add), remote.forEach(web.add)]);
    } finally {
      _sockets.remove(remote);
      _sockets.remove(local);
      unawaited(remote.close());
      unawaited(local?.close());
    }
  }
}
