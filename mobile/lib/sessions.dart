import 'dart:async';

import 'package:material_ui/material_ui.dart';

import 'remote.dart';
import 'settings.dart';
import 'kit.dart';
import 'tools.dart';
import 'questions.dart';
import 'workspace.dart';

part 'home.dart';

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
            FilledButton.tonalIcon(
              icon: const Icon(Icons.reply_rounded),
              onPressed: () => showQuestion(context, remote, item),
              label: const Text('Answer'),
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

String? modelField(String agent) => switch (agent) {
  'claude-code' => 'claude_model',
  'codex' => 'codex_model',
  'pi' => 'pi_model',
  'agy' => 'agy_model',
  'kimi' => 'kimi_model',
  _ => null,
};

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
  final model = TextEditingController();
  final title = TextEditingController();
  bool worktree = false;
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
    model.dispose();
    title.dispose();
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
          if (title.text.trim().isNotEmpty) 'name': title.text.trim(),
          if (worktree) 'worktree': true,
          if (model.text.trim().isNotEmpty && modelField(agent) != null)
            modelField(agent)!: model.text.trim(),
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

  void details(Session session) {
    showModalBottomSheet<void>(
      context: context,
      showDragHandle: true,
      useSafeArea: true,
      builder: (context) => SafeArea(
        child: ListView(
          shrinkWrap: true,
          padding: const EdgeInsets.fromLTRB(18, 0, 18, 24),
          children: [
            Text(session.title, style: Theme.of(context).textTheme.titleLarge),
            const SizedBox(height: 16),
            ListTile(
              contentPadding: EdgeInsets.zero,
              leading: AgentMark(session.agent),
              title: Text(labelFor(session.agent)),
              subtitle: Text(
                [
                  if (session.model.isNotEmpty) session.model,
                  if (session.phase.isNotEmpty) session.phase,
                  remote.computer.label,
                ].join('  ·  '),
              ),
            ),
            if (session.tokens > 0)
              Text(
                '${shortNumber(session.tokens)} tokens${session.cost == null ? '' : '  ·  USD ${session.cost!.toStringAsFixed(2)} estimated'}',
                style: const TextStyle(color: pale),
              ),
            const SizedBox(height: 14),
            Group([
              if (session.project.isNotEmpty)
                LinkRow(
                  Icons.folder_outlined,
                  'Project folder',
                  () => pushPage(
                    context,
                    FilesPage(remote, initial: session.project),
                  ),
                  sub: session.project,
                  tint: blue,
                ),
              LinkRow(
                Icons.manage_search_rounded,
                'Search messages',
                () => showTool(
                  context,
                  remote,
                  'sessions/deep',
                  'Message search',
                ),
              ),
              LinkRow(
                Icons.space_dashboard_outlined,
                'Full dashboard',
                () => _dashboard(context, remote),
                tint: mint,
              ),
            ]),
            const SizedBox(height: 16),
            SelectableText(
              session.id,
              style: const TextStyle(color: pale, fontSize: 12),
            ),
          ],
        ),
      ),
    );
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
              tooltip: session == null ? 'Full dashboard' : 'Session details',
              icon: Icon(
                session == null
                    ? Icons.space_dashboard_outlined
                    : Icons.more_horiz,
              ),
              onPressed: () => session == null
                  ? _dashboard(context, remote)
                  : details(session),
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
                          isExpanded: true,
                          items: [
                            const DropdownMenuItem(
                              value: '',
                              child: Text('Computer default'),
                            ),
                            for (final entry in agents.entries)
                              DropdownMenuItem(
                                value: entry.key,
                                child: Row(
                                  children: [
                                    AgentMark(entry.key, size: 30),
                                    const SizedBox(width: 12),
                                    Flexible(
                                      child: Text(
                                        entry.value.$1,
                                        overflow: TextOverflow.ellipsis,
                                      ),
                                    ),
                                  ],
                                ),
                              ),
                          ],
                          onChanged: (v) => setState(() {
                            model.clear();
                            agent = v ?? '';
                          }),
                        ),
                        if (modelField(agent) != null) ...[
                          const _Heading('Model'),
                          TextField(
                            controller: model,
                            autocorrect: false,
                            decoration: InputDecoration(
                              hintText: 'Use ${labelFor(agent)} default',
                            ),
                          ),
                        ],
                        const _Heading('Project folder'),
                        TextField(
                          controller: project,
                          autocorrect: false,
                          decoration: InputDecoration(
                            hintText: 'Computer default',
                            suffixIcon: IconButton(
                              tooltip: 'Choose a folder',
                              icon: const Icon(Icons.folder_open_outlined),
                              onPressed: () async {
                                final value = await Navigator.push<String>(
                                  context,
                                  MaterialPageRoute(
                                    builder: (_) =>
                                        FilesPage(remote, selectFolder: true),
                                  ),
                                );
                                if (mounted && value != null) {
                                  project.text = value;
                                }
                              },
                            ),
                          ),
                        ),
                        if (remote.state.sessions.values.any(
                          (s) => s.project.isNotEmpty,
                        ))
                          SingleChildScrollView(
                            scrollDirection: Axis.horizontal,
                            child: Row(
                              children: [
                                for (final path
                                    in remote.state.sessions.values
                                        .map((s) => s.project)
                                        .where((s) => s.isNotEmpty)
                                        .toSet()
                                        .take(7))
                                  Padding(
                                    padding: const EdgeInsets.only(
                                      top: 5,
                                      right: 8,
                                    ),
                                    child: ActionChip(
                                      avatar: const Icon(
                                        Icons.folder_outlined,
                                        size: 16,
                                      ),
                                      label: Text(
                                        path.split(RegExp(r'[/\\]')).last,
                                      ),
                                      onPressed: () => project.text = path,
                                    ),
                                  ),
                              ],
                            ),
                          ),
                        const _Heading('Session name'),
                        TextField(
                          controller: title,
                          decoration: const InputDecoration(
                            hintText: 'Use the task as the title',
                          ),
                        ),
                        SwitchListTile.adaptive(
                          contentPadding: EdgeInsets.zero,
                          title: const Text('Use a new Git worktree'),
                          value: worktree,
                          onChanged: (v) => setState(() => worktree = v),
                        ),
                        TextButton.icon(
                          onPressed: () => showTool(
                            context,
                            remote,
                            'sessions/new',
                            'Advanced launch',
                          ),
                          icon: const Icon(Icons.tune),
                          label: const Text('All launch options'),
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
  Widget build(BuildContext context) {
    final code = const ['Command', 'Output', 'Error'].contains(from);
    final mine = const ['Task', 'User', 'user', 'human'].contains(from);
    final tone = from == 'Error'
        ? rose
        : from == 'Result'
        ? mint
        : code
        ? blue
        : mine
        ? pale
        : lilac;
    return Container(
      margin: EdgeInsets.fromLTRB(mine ? 32 : 0, 7, 0, 7),
      padding: EdgeInsets.all(mine || code ? 14 : 4),
      decoration: BoxDecoration(
        color: mine
            ? const Color(0xff292e49)
            : code
            ? tile
            : Colors.transparent,
        borderRadius: BorderRadius.circular(16),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Icon(
                mine
                    ? Icons.person_outline_rounded
                    : code
                    ? Icons.terminal_rounded
                    : from == 'Result'
                    ? Icons.check_circle_outline
                    : Icons.auto_awesome_outlined,
                color: tone,
                size: 16,
              ),
              const SizedBox(width: 7),
              Expanded(
                child: Text(
                  mine
                      ? 'You'
                      : from.isEmpty
                      ? 'Session'
                      : from,
                  style: TextStyle(
                    fontWeight: FontWeight.w600,
                    fontSize: 13,
                    color: tone,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 6),
          SelectableText(
            text,
            style: TextStyle(
              fontSize: code ? 13 : 16,
              fontFamily: code ? 'monospace' : null,
              height: 1.48,
            ),
          ),
        ],
      ),
    );
  }
}
