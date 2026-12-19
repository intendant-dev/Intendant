import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/foundation.dart';

import 'pairing.dart';

typedef Json = Map<String, dynamic>;

String field(Json source, String name) =>
    source[name] is String ? (source[name] as String).trim() : '';

class Session {
  Session(this.id);
  final String id;
  String name = '',
      task = '',
      agent = '',
      project = '',
      source = '',
      backendId = '';
  bool live = false;
  String phase = '';
  String get title => name.isNotEmpty
      ? name
      : task.isNotEmpty
      ? task
      : id;
  final lines = <({String from, String text})>[];
  String delta = '';
  bool hydrated = false;

  void update(Json event) {
    for (final key in ['name', 'display_name', 'thread_name']) {
      if (field(event, key).isNotEmpty) {
        name = field(event, key);
        break;
      }
    }
    if (field(event, 'task').isNotEmpty) task = field(event, 'task');
    if (field(event, 'phase').isNotEmpty) phase = field(event, 'phase');
    if (field(event, 'project_root').isNotEmpty) {
      project = field(event, 'project_root');
    }
    if (field(event, 'resume_id').isNotEmpty) {
      backendId = field(event, 'resume_id');
    }
    if (field(event, 'backend_session_id').isNotEmpty) {
      backendId = field(event, 'backend_session_id');
    }
    if (field(event, 'source').isNotEmpty) source = field(event, 'source');
    for (final key in [
      'external_agent',
      'backend_source',
      'source_label',
      'source',
    ]) {
      if (field(event, key).isNotEmpty) {
        agent = field(event, key);
        break;
      }
    }
  }

  void append(String from, String text) {
    if (text.isEmpty) return;
    lines.add((
      from: from,
      text: text.length > 16384 ? '${text.substring(0, 16384)}…' : text,
    ));
    if (lines.length > 150) lines.removeAt(0);
  }

  void replay(Json entry) {
    // A transcript is display-only. In particular, an archived approval
    // never becomes an actionable prompt.
    if (entry['level'] == 'debug') return;
    final type = entry['event'] ?? entry['kind'];
    switch (type) {
      case 'model_response':
        append('Agent', field(entry, 'summary'));
      case 'agent_started':
        append('Command', field(entry, 'commands_preview'));
      case 'agent_output':
        append('Output', field(entry, 'stdout'));
        append('Error', field(entry, 'stderr'));
      case 'approval_required' || 'approval_resolved' || 'user_question':
        return;
      default:
        final content = entry['content'] ?? entry['text'] ?? entry['message'];
        if (content is String) {
          append(
            (entry['source'] ?? entry['kind'] ?? 'Session').toString(),
            content,
          );
        }
    }
  }

  Json message(String text, {bool steer = false}) {
    if (steer) {
      if (!live) throw const PhoneError('The session has ended.');
      return {
        'action': 'steer',
        'session_id': id,
        'text': text,
        'id': 'phone-${DateTime.now().microsecondsSinceEpoch}',
      };
    }
    if (live) {
      return {
        'action': 'start_task',
        'session_id': id,
        'task': text,
        'follow_up_id': 'phone-${DateTime.now().microsecondsSinceEpoch}',
      };
    }
    return {
      'action': 'resume_session',
      'session_id': id,
      'task': text,
      'source': source.isEmpty ? 'intendant' : source,
      'resume_id': backendId.isEmpty ? id : backendId,
      if (project.isNotEmpty) 'project_root': project,
      'direct': true,
    };
  }
}

class Pending {
  Pending(this.id, this.session, this.command, this.questions);
  final int id;
  final String session, command;
  final List<Json> questions;
  bool sending = false;
}

/// One independent, in-memory replica per computer. Log history is never
/// an authority source. Only the current socket can populate the inbox.
class RemoteState {
  final sessions = <String, Session>{};
  final pending = <int, Pending>{};
  String? notice;
  String? capacity;
  String? get banner => notice ?? capacity;

  void disconnected() {
    pending.clear();
    capacity = null;
    notice = null;
    for (final session in sessions.values) {
      session.live = false;
      session.phase = '';
      session.delta = '';
      session.hydrated = false;
    }
  }

  void catalog(List rows) {
    for (final row in rows.whereType<Json>()) {
      final id = field(row, 'session_id');
      if (id.isEmpty || field(row, 'role') == 'resident') continue;
      sessions.putIfAbsent(id, () => Session(id)).update(row);
    }
  }

  void event(Json data) {
    final kind = field(data, 'event');
    final id = field(data, 'session_id');
    if (kind == 'capacity_state' && data['view'] is Json) {
      final view = data['view'] as Json;
      final count = view['queued'] is int ? view['queued'] as int : 0;
      capacity = count > 0
          ? '$count ${count == 1 ? "task is" : "tasks are"} waiting for space on this computer. Work starts automatically.'
          : view['admissions_deferred'] == true
          ? 'This computer is busy. New tasks will wait in the queue.'
          : null;
      return;
    }
    final number = data['id'];
    if (kind == 'approval_resolved' && number is int) {
      if (id.isEmpty || pending[number]?.session == id) pending.remove(number);
      return;
    }
    if (kind == 'approval_required' || kind == 'user_question') {
      if (number is! int) return;
      final command = field(data, 'command');
      final questions = data['questions'] is List
          ? (data['questions'] as List).whereType<Json>().toList()
          : <Json>[];
      if (command.isEmpty && questions.isEmpty) return;
      pending[number] = Pending(number, id, command, questions);
    }
    if (kind == 'loop_error' || data['t'] == 'error') {
      notice = (data['message'] ?? data['error'] ?? 'Request refused')
          .toString();
    }
    if (id.isEmpty) return;
    if (const {
      'session_started',
      'session_identity',
      'session_attached',
      'turn_started',
      'status',
      'approval_required',
      'user_question',
    }.contains(kind)) {
      final session = sessions.putIfAbsent(id, () => Session(id));
      session.live = true;
      session.update(data);
      if (kind == 'turn_started') session.phase = 'Working';
    }
    final session = sessions[id];
    if (session == null) return;
    switch (kind) {
      case 'session_ended':
        session.live = false;
        session.phase = 'Ended';
        session.append('Session', field(data, 'reason'));
        pending.removeWhere((_, item) => item.session == id);
      case 'model_response_delta':
        if (session.delta.length < 16384) {
          session.delta += (data['text'] as String?) ?? '';
        }
      case 'model_response':
        session.append(
          'Agent',
          session.delta.isEmpty ? field(data, 'summary') : session.delta,
        );
        session.delta = '';
      case 'log_entry':
        if (data['level'] != 'debug') {
          session.append(field(data, 'source'), field(data, 'content'));
        }
      case 'agent_started':
        session.append('Command', field(data, 'commands_preview'));
      case 'agent_output':
        session.append('Output', field(data, 'stdout'));
        session.append('Error', field(data, 'stderr'));
      case 'session_note' || 'user_notification':
        session.append('Note', field(data, 'text'));
      case 'done_signal' || 'task_complete':
        session.phase = 'Complete';
        session.append(
          'Result',
          field(data, kind == 'done_signal' ? 'message' : 'summary'),
        );
      case 'follow_up_status' || 'steer_cancelled':
        session.append('Delivery', field(data, 'reason'));
    }
  }

  Json respond(Pending item, bool allow, {Map<String, String>? answers}) {
    if (!identical(pending[item.id], item) || item.sending) {
      throw const PhoneError('This request is no longer available.');
    }
    if (allow && item.questions.isNotEmpty && answers == null) {
      throw const PhoneError('Answer the question first.');
    }
    return {
      'action': !allow
          ? 'deny'
          : answers == null
          ? 'approve'
          : 'answer_question',
      'id': item.id,
      if (item.session.isNotEmpty) 'session_id': item.session,
      if (answers != null && allow) 'answers': answers,
    };
  }
}

class Remote extends ChangeNotifier {
  Remote(this.computer);
  final Computer computer;
  final state = RemoteState();
  WebSocket? _events;
  HttpClient? _http;
  Timer? _retry, _redraw;
  int _generation = 0, _tries = 0;
  bool _disposed = false;
  bool viaConnect = false;
  String? error;
  bool get connected => _events?.readyState == WebSocket.open;
  String get status => connected
      ? (viaConnect ? 'Via Connect' : 'Connected')
      : error == null
      ? 'Connecting…'
      : 'Offline';
  void _notify() {
    if (_disposed || _redraw != null) return;
    _redraw = Timer(const Duration(milliseconds: 80), () {
      _redraw = null;
      if (!_disposed) notifyListeners();
    });
  }

  void pause() {
    ++_generation;
    _retry?.cancel();
    _http?.close(force: true);
    _http = null;
    unawaited(_events?.close());
    _events = null;
    state.disconnected();
    _notify();
  }

  Future<void> connect() async {
    if (_disposed) return;
    pause();
    final generation = _generation;
    error = null;
    try {
      final client = pinnedClient(
        computer,
        onRoute: (relayed) {
          if (_generation == generation) viaConnect = relayed;
        },
      );
      _http = client;
      await checkOwner(client, computer);
      if (_generation != generation) return;
      final socket = await WebSocket.connect(
        computer.origin.replace(scheme: 'wss', path: '/ws').toString(),
        customClient: client,
        headers: {'Origin': computer.origin.origin},
      ).timeout(networkTimeout);
      if (_generation != generation) {
        await socket.close();
        return;
      }
      _events = socket;
      _tries = 0;
      socket.pingInterval = const Duration(seconds: 22);
      socket.listen(
        (data) {
          if (generation != _generation ||
              data is! String ||
              data.length > 4194304) {
            return;
          }
          try {
            final event = jsonDecode(data);
            if (event is Json &&
                (event['event'] != null || event['t'] == 'error')) {
              state.event(event);
              _notify();
            }
          } on FormatException {
            return;
          }
        },
        onDone: () => _lost(generation),
        onError: (Object _) => _lost(generation),
        cancelOnError: true,
      );
      _notify();
      await refresh();
    } catch (e) {
      _lost(generation, e);
    }
  }

  void _lost(int generation, [Object? reason]) {
    if (_generation != generation) return;
    pause();
    error = describeFailure(reason ?? const SocketException('Disconnected'));
    if (reason is PhoneError || reason is HandshakeException) return;
    _retry = Timer(Duration(seconds: 1 << (_tries++).clamp(1, 5)), connect);
  }

  Future<void> refresh() async {
    final generation = _generation;
    if (!connected) return connect();
    try {
      final rows = await readJson(
        _http!,
        computer.origin.replace(
          path: '/api/sessions',
          queryParameters: {'limit': '50'},
        ),
      );
      if (_generation != generation) return;
      if (rows is! List) throw const FormatException();
      state.catalog(rows);
      state.notice = null;
    } catch (_) {
      if (_generation == generation) {
        state.notice = 'Couldn’t load recent sessions. Pull down to retry.';
      }
    }
    _notify();
  }

  Future<void> history(Session session) async {
    if (!connected || session.hydrated) return;
    final generation = _generation;
    final previous = session.lines.length;
    final body = await readJson(
      _http!,
      computer.origin.replace(
        pathSegments: ['api', 'session', session.id],
        queryParameters: {
          'limit': '80',
          if (session.source.isNotEmpty) 'source': session.source,
        },
      ),
    );
    if (_generation != generation ||
        body is! Json ||
        body['entries'] is! List) {
      return;
    }
    final fresh = session.lines.skip(previous).toList();
    session.lines.clear();
    for (final entry in (body['entries'] as List).whereType<Json>()) {
      session.replay(entry);
    }
    for (final line in fresh) {
      if (!session.lines.contains(line)) session.append(line.from, line.text);
    }
    session.hydrated = true;
    _notify();
  }

  void send(Json message) {
    if (!connected) {
      throw const PhoneError('Reconnect before sending. Nothing was queued.');
    }
    state.notice = null;
    _events!.add(jsonEncode(message));
  }

  void decide(Pending item, bool approve, {Map<String, String>? answers}) {
    send(state.respond(item, approve, answers: answers));
    item.sending = true;
    _notify();
    // Never silently retry writes. Reconcile an unconfirmed decision
    // against a fresh daemon replay instead of reusing a stale card.
    final generation = _generation;
    Timer(const Duration(seconds: 12), () {
      if (_generation == generation &&
          identical(item, state.pending[item.id])) {
        unawaited(connect());
      }
    });
  }

  @override
  void dispose() {
    _disposed = true;
    _redraw?.cancel();
    pause();
    super.dispose();
  }
}
