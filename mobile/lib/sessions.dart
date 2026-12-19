import 'dart:async';

import 'package:material_ui/material_ui.dart';

import 'remote.dart';
import 'settings.dart';
import 'workspace.dart';

const accent = Color(0xffa6aeff);
const secondary = Color(0xffa7aebe);
const amber = Color(0xfff2c17f);
const surface = Color(0xff161922);

class ComputerCard extends StatelessWidget {
  const ComputerCard({
    super.key,
    required this.remote,
    required this.open,
    required this.details,
  });
  final Remote remote;
  final VoidCallback open, details;
  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: remote,
    builder: (context, _) {
      final pending = remote.state.pending.length;
      final live = remote.state.sessions.values.where((s) => s.live).length;
      return Padding(
        padding: const EdgeInsets.only(bottom: 12),
        child: Material(
          color: surface,
          borderRadius: BorderRadius.circular(17),
          clipBehavior: Clip.antiAlias,
          child: ListTile(
            contentPadding: const EdgeInsets.fromLTRB(18, 10, 6, 10),
            leading: Icon(
              Icons.computer_rounded,
              color: remote.connected ? accent : secondary,
            ),
            title: Text(
              remote.computer.label,
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
            ),
            subtitle: Text(
              pending > 0
                  ? '$pending awaiting review'
                  : remote.connected
                  ? '${remote.status}  ·  $live live'
                  : remote.status,
              style: TextStyle(color: pending > 0 ? amber : secondary),
            ),
            onTap: open,
            trailing: IconButton(
              tooltip: 'Pairing details',
              icon: const Icon(Icons.more_horiz),
              onPressed: details,
            ),
          ),
        ),
      );
    },
  );
}

void _notice(BuildContext context, String message) {
  ScaffoldMessenger.of(context)
    ..hideCurrentSnackBar()
    ..showSnackBar(SnackBar(content: Text(message)));
}

void _dashboard(BuildContext context, Remote remote) {
  Navigator.push(
    context,
    MaterialPageRoute(builder: (_) => Workspace(remote.computer)),
  );
}

class Sessions extends StatefulWidget {
  const Sessions(this.remote, {super.key});
  final Remote remote;
  @override
  State<Sessions> createState() => _SessionsState();
}

class _SessionsState extends State<Sessions> {
  Remote get remote => widget.remote;
  String query = '';
  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: remote,
    builder: (context, _) {
      final items = remote.state.sessions.values.where(
        (session) => '${session.title} ${session.agent} ${session.project}'
            .toLowerCase()
            .contains(query),
      );
      final live = items.where((s) => s.live).toList();
      final recent = items.where((s) => !s.live).toList();
      final pending = remote.state.pending.values.toList();
      return Scaffold(
        appBar: AppBar(
          title: Text(remote.computer.label, overflow: TextOverflow.ellipsis),
          actions: [
            IconButton(
              tooltip: 'Settings',
              icon: const Icon(Icons.settings_outlined),
              onPressed: () => Navigator.push(
                context,
                MaterialPageRoute(
                  builder: (_) => ComputerSettings(remote.computer),
                ),
              ),
            ),
            IconButton(
              tooltip: 'Full dashboard',
              icon: const Icon(Icons.dashboard_outlined),
              onPressed: () => _dashboard(context, remote),
            ),
          ],
        ),
        body: SafeArea(
          child: RefreshIndicator(
            onRefresh: remote.refresh,
            child: ListView(
              physics: const AlwaysScrollableScrollPhysics(),
              padding: const EdgeInsets.fromLTRB(20, 6, 20, 100),
              children: [
                Row(
                  children: [
                    Icon(
                      Icons.circle,
                      size: 9,
                      color: remote.connected ? const Color(0xff58c08c) : amber,
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        '${remote.status}  ·  ${remote.computer.ip}',
                        style: const TextStyle(color: secondary),
                      ),
                    ),
                    if (!remote.connected)
                      TextButton(
                        onPressed: remote.connect,
                        child: const Text('Reconnect'),
                      ),
                  ],
                ),
                if (remote.error != null || remote.state.banner != null)
                  Padding(
                    padding: const EdgeInsets.symmetric(vertical: 15),
                    child: Text(
                      remote.error ?? remote.state.banner!,
                      style: const TextStyle(color: amber),
                    ),
                  ),
                if (pending.isNotEmpty) ...[
                  const _Heading('Needs your attention'),
                  for (final item in pending)
                    _Request(remote, item, key: ObjectKey(item)),
                ],
                const SizedBox(height: 18),
                TextField(
                  onChanged: (v) =>
                      setState(() => query = v.trim().toLowerCase()),
                  decoration: const InputDecoration(
                    filled: true,
                    fillColor: surface,
                    prefixIcon: Icon(Icons.search),
                    hintText: 'Find a session',
                    border: OutlineInputBorder(
                      borderSide: BorderSide.none,
                      borderRadius: BorderRadius.all(Radius.circular(14)),
                    ),
                  ),
                ),
                for (final section in [live, recent])
                  if (section.isNotEmpty) ...[
                    _Heading(
                      section == live ? 'Live sessions' : 'Recent sessions',
                    ),
                    for (final session in section)
                      ListTile(
                        contentPadding: const EdgeInsets.symmetric(
                          vertical: 4,
                          horizontal: 2,
                        ),
                        title: Text(
                          session.title,
                          maxLines: 2,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(fontWeight: FontWeight.w600),
                        ),
                        subtitle: Text(
                          [
                            if (session.agent.isNotEmpty) session.agent,
                            if (session.phase.isNotEmpty) session.phase,
                            if (session.project.isNotEmpty) session.project,
                          ].join('  ·  '),
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                        ),
                        trailing: const Icon(
                          Icons.chevron_right,
                          color: secondary,
                        ),
                        onTap: () => Navigator.push(
                          context,
                          MaterialPageRoute(
                            builder: (_) => Conversation(remote, session),
                          ),
                        ),
                      ),
                  ],
                if (items.isEmpty && remote.connected)
                  Padding(
                    padding: const EdgeInsets.symmetric(vertical: 44),
                    child: Text(
                      query.isEmpty
                          ? 'Start a task to see it here.'
                          : 'No matching sessions.',
                      textAlign: TextAlign.center,
                      style: const TextStyle(color: secondary),
                    ),
                  ),
                const SizedBox(height: 18),
                OutlinedButton.icon(
                  onPressed: () => _dashboard(context, remote),
                  icon: const Icon(Icons.dashboard_outlined),
                  label: const Text('Full dashboard'),
                ),
                const Text(
                  'Displays, terminal, files and more',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: secondary, fontSize: 12),
                ),
              ],
            ),
          ),
        ),
        floatingActionButton: remote.connected
            ? FloatingActionButton.extended(
                onPressed: () => Navigator.push(
                  context,
                  MaterialPageRoute(builder: (_) => Conversation(remote, null)),
                ),
                icon: const Icon(Icons.add),
                label: const Text('New task'),
              )
            : null,
      );
    },
  );
}

class _Heading extends StatelessWidget {
  const _Heading(this.label);
  final String label;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.only(top: 22, bottom: 8),
    child: Text(
      label,
      style: const TextStyle(
        color: accent,
        fontWeight: FontWeight.bold,
        fontSize: 16,
      ),
    ),
  );
}

class _Request extends StatelessWidget {
  const _Request(this.remote, this.item, {super.key});
  final Remote remote;
  final Pending item;
  @override
  Widget build(BuildContext context) {
    final session = remote.state.sessions[item.session];
    final question = item.questions.isNotEmpty;
    Future<void> decide(bool approve) async {
      if (approve && !question) {
        final confirmed = await showDialog<bool>(
          context: context,
          builder: (context) => AlertDialog(
            title: Text('Approve on ${remote.computer.label}?'),
            scrollable: true,
            content: SelectableText(item.command),
            actions: [
              TextButton(
                onPressed: () => Navigator.pop(context),
                child: const Text('Cancel'),
              ),
              FilledButton(
                onPressed: () => Navigator.pop(context, true),
                child: const Text('Approve once'),
              ),
            ],
          ),
        );
        if (confirmed != true || !context.mounted) return;
      }
      try {
        remote.decide(item, approve);
      } catch (e) {
        if (context.mounted) _notice(context, e.toString());
      }
    }

    return Container(
      margin: const EdgeInsets.symmetric(vertical: 6),
      padding: const EdgeInsets.all(16),
      decoration: BoxDecoration(
        color: surface,
        borderRadius: BorderRadius.circular(16),
        border: Border.all(color: const Color(0x66e4a85b)),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Text(
            session?.title ??
                (item.session.isEmpty ? remote.computer.label : item.session),
            maxLines: 2,
            overflow: TextOverflow.ellipsis,
            style: const TextStyle(color: amber),
          ),
          const SizedBox(height: 10),
          SelectableText(
            question
                ? item.questions.map((q) => field(q, 'question')).join('\n')
                : item.command,
            style: TextStyle(
              fontFamily: question ? null : 'monospace',
              fontSize: 14,
            ),
          ),
          const SizedBox(height: 12),
          if (item.sending)
            const Text('Waiting for the computer…')
          else if (question)
            OutlinedButton(
              onPressed: () => _dashboard(context, remote),
              child: const Text('Answer in dashboard'),
            )
          else
            Row(
              mainAxisAlignment: MainAxisAlignment.end,
              children: [
                TextButton(
                  onPressed: () => decide(false),
                  child: const Text('Deny'),
                ),
                const SizedBox(width: 12),
                FilledButton.tonal(
                  onPressed: () => decide(true),
                  child: const Text('Review'),
                ),
              ],
            ),
        ],
      ),
    );
  }
}

class Conversation extends StatefulWidget {
  const Conversation(this.remote, this.session, {super.key});
  final Remote remote;
  final Session? session;
  @override
  State<Conversation> createState() => _ConversationState();
}

class _ConversationState extends State<Conversation> {
  final draft = TextEditingController();
  final project = TextEditingController();
  Remote get remote => widget.remote;
  String agent = '';
  bool steer = false;
  String? historyError;
  @override
  void initState() {
    super.initState();
    final session = widget.session;
    if (session != null) {
      unawaited(
        remote.history(session).catchError((_) {
          if (mounted) {
            setState(
              () => historyError =
                  'History unavailable. Live updates are still shown.',
            );
          }
        }),
      );
    }
  }

  @override
  void dispose() {
    draft.dispose();
    project.dispose();
    super.dispose();
  }

  void submit() {
    final text = draft.text.trim();
    if (text.isEmpty) return;
    final session = widget.session;
    try {
      if (session == null) {
        remote.send({
          'action': 'create_session',
          'task': text,
          if (agent.isNotEmpty) 'agent': agent,
          if (project.text.trim().isNotEmpty)
            'project_root': project.text.trim(),
        });
        _notice(
          context,
          remote.state.capacity ?? 'Task sent to ${remote.computer.label}.',
        );
        Navigator.pop(context);
      } else {
        remote.send(session.message(text, steer: steer && session.live));
        draft.clear();
        _notice(context, steer ? 'Steering message sent.' : 'Message sent.');
      }
    } catch (e) {
      _notice(context, e.toString());
    }
  }

  Future<void> stop(Session session) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('Interrupt this session?'),
        content: Text(session.title),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Keep running'),
          ),
          TextButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('Interrupt'),
          ),
        ],
      ),
    );
    if (confirmed == true && mounted && session.live) {
      try {
        remote.send({'action': 'interrupt', 'session_id': session.id});
      } catch (e) {
        _notice(context, e.toString());
      }
    }
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: remote,
    builder: (context, _) {
      final session = widget.session;
      final lines = session?.lines ?? [];
      final reverse = lines.reversed.toList();
      final delta = session?.delta ?? '';
      return Scaffold(
        appBar: AppBar(
          title: Text(
            session?.title ?? 'New task',
            overflow: TextOverflow.ellipsis,
          ),
          actions: [
            if (session != null && session.live)
              IconButton(
                tooltip: 'Interrupt',
                icon: const Icon(Icons.stop_circle_outlined),
                onPressed: () => stop(session),
              ),
            IconButton(
              tooltip: 'Full dashboard',
              icon: const Icon(Icons.dashboard_outlined),
              onPressed: () => _dashboard(context, remote),
            ),
          ],
        ),
        body: SafeArea(
          child: Padding(
            padding: const EdgeInsets.fromLTRB(16, 4, 16, 12),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text(
                  '${remote.computer.label}  ·  ${remote.connected ? (session?.live == true
                            ? "Live"
                            : session == null
                            ? "Connected"
                            : "History") : remote.status}',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(color: secondary, fontSize: 13),
                ),
                if (!remote.connected)
                  TextButton(
                    onPressed: remote.connect,
                    child: const Text('Reconnect'),
                  ),
                if (remote.state.banner != null)
                  Padding(
                    padding: const EdgeInsets.only(top: 8),
                    child: Text(
                      remote.state.banner!,
                      style: const TextStyle(color: amber),
                    ),
                  ),
                if (session == null)
                  Expanded(
                    child: ListView(
                      children: [
                        const _Heading('Agent'),
                        DropdownButtonFormField<String>(
                          initialValue: agent,
                          items:
                              const {
                                    '': 'Computer default',
                                    'codex': 'Codex',
                                    'claude-code': 'Claude Code',
                                    'kimi': 'Kimi',
                                    'pi': 'Pi',
                                    'internal': 'Intendant',
                                  }.entries
                                  .map(
                                    (v) => DropdownMenuItem(
                                      value: v.key,
                                      child: Text(v.value),
                                    ),
                                  )
                                  .toList(),
                          onChanged: (value) =>
                              setState(() => agent = value ?? ''),
                        ),
                        const _Heading('Project folder'),
                        TextField(
                          controller: project,
                          decoration: const InputDecoration(
                            hintText: 'Use computer default',
                          ),
                        ),
                      ],
                    ),
                  )
                else
                  Expanded(
                    child: ListView(
                      reverse: true,
                      children: [
                        for (final item in remote.state.pending.values.where(
                          (i) => i.session == session.id,
                        ))
                          _Request(remote, item, key: ObjectKey(item)),
                        if (delta.isNotEmpty) _Line('Agent', delta),
                        for (final line in reverse) _Line(line.from, line.text),
                        if (historyError != null)
                          Text(
                            historyError!,
                            style: const TextStyle(color: amber),
                          ),
                        if (session.task.isNotEmpty)
                          _Line('Task', session.task),
                      ],
                    ),
                  ),
                if (session?.live == true)
                  Row(
                    children: [
                      ChoiceChip(
                        label: const Text('Follow up'),
                        selected: !steer,
                        onSelected: (_) => setState(() => steer = false),
                      ),
                      const SizedBox(width: 8),
                      ChoiceChip(
                        label: const Text('Steer now'),
                        selected: steer,
                        onSelected: (_) => setState(() => steer = true),
                      ),
                    ],
                  ),
                const SizedBox(height: 8),
                Row(
                  crossAxisAlignment: CrossAxisAlignment.end,
                  children: [
                    Expanded(
                      child: TextField(
                        controller: draft,
                        minLines: 1,
                        maxLines: 5,
                        textCapitalization: TextCapitalization.sentences,
                        decoration: InputDecoration(
                          filled: true,
                          fillColor: surface,
                          hintText: session == null
                              ? 'Describe the task…'
                              : session.live
                              ? 'Send a message…'
                              : 'Resume with a message…',
                          border: OutlineInputBorder(
                            borderRadius: BorderRadius.circular(16),
                            borderSide: BorderSide.none,
                          ),
                        ),
                      ),
                    ),
                    const SizedBox(width: 8),
                    IconButton.filled(
                      tooltip: 'Send',
                      icon: const Icon(Icons.arrow_upward_rounded),
                      onPressed: remote.connected ? submit : null,
                    ),
                  ],
                ),
              ],
            ),
          ),
        ),
      );
    },
  );
}

class _Line extends StatelessWidget {
  const _Line(this.from, this.text);
  final String from, text;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.symmetric(vertical: 10),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(
          from.isEmpty ? 'Session' : from,
          style: const TextStyle(
            color: accent,
            fontSize: 13,
            fontWeight: FontWeight.w600,
          ),
        ),
        const SizedBox(height: 5),
        SelectableText(
          text,
          style: const TextStyle(fontSize: 16, height: 1.45),
        ),
      ],
    ),
  );
}
