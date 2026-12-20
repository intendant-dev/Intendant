import 'dart:async';
import 'dart:math' as math;

import 'package:material_ui/material_ui.dart';

import 'kit.dart';
import 'pairing.dart';
import 'remote.dart';

class ToolsPane extends StatefulWidget {
  const ToolsPane(this.remote, {super.key});
  final Remote remote;
  @override
  State<ToolsPane> createState() => _ToolList();
}

typedef Tool = (IconData, String, String, String);

const tools = <String, List<Tool>>{
  'Computer': [
    (
      Icons.folder_open_outlined,
      'Files',
      'Browse folders and edit text files',
      'files',
    ),
    (
      Icons.terminal_rounded,
      'Terminal',
      'Interactive shells on this computer',
      'terminal/shell',
    ),
    (
      Icons.desktop_windows_rounded,
      'Live display',
      'View and control a screen',
      'displays',
    ),
    (Icons.view_in_ar_rounded, 'Station', 'Arrange your workspace', 'station'),
    (
      Icons.swap_vert_rounded,
      'Transfers',
      'Upload and download files',
      'files/transfers',
    ),
  ],
  'Work': [
    (
      Icons.bolt_rounded,
      'Activity',
      'Live messages and events',
      'activity/log',
    ),
    (
      Icons.manage_search,
      'Message search',
      'Search across conversations',
      'sessions/deep',
    ),
    (
      Icons.account_tree_outlined,
      'Worktrees',
      'Branches and isolated folders',
      'sessions/worktrees',
    ),
    (
      Icons.cloud_queue_rounded,
      'Cloud workers',
      'Manage remote tasks',
      'sessions/cloud',
    ),
    (Icons.psychology_outlined, 'Memory', 'Find saved context', 'memory'),
    (
      Icons.tune_rounded,
      'Launch options',
      'All agent and project controls',
      'sessions/new',
    ),
    (
      Icons.history_rounded,
      'Session history',
      'All sessions and recovery',
      'sessions/recent',
    ),
    (
      Icons.compare_arrows,
      'Changes',
      'Inspect edits and rollback history',
      'activity/changes',
    ),
    (
      Icons.data_object,
      'Context',
      'Inspect the active context',
      'activity/context',
    ),
    (
      Icons.layers_outlined,
      'Managed context',
      'Manage context and archives',
      'activity/managed',
    ),
    (
      Icons.playlist_play,
      'Controls',
      'Current task controls',
      'activity/control',
    ),
  ],
  'System': [
    (Icons.insights_rounded, 'Usage', 'Tokens and estimated costs', 'stats'),
    (
      Icons.extension_outlined,
      'Plugins & skills',
      'Review and enable integrations',
      'plugins',
    ),
    (
      Icons.verified_user_outlined,
      'Access',
      'People, devices and permissions',
      'access/overview',
    ),
    (
      Icons.lock_outline_rounded,
      'Vault',
      'Stored credentials and leases',
      'vault',
    ),
    (Icons.hub_outlined, 'Peers', 'Manage linked computers', 'access/peers'),
    (
      Icons.bug_report_outlined,
      'Debug',
      'Troubleshoot the connection',
      'debug',
    ),
    (
      Icons.space_dashboard_outlined,
      'Full dashboard',
      'Open the complete computer interface',
      '',
    ),
  ],
};

class _ToolList extends State<ToolsPane> {
  String query = '';
  void open(Tool t) {
    final r = widget.remote;
    switch (t.$4) {
      case 'files':
        pushPage(context, FilesPage(r));
      case 'stats':
        pushPage(context, UsagePage(r));
      case 'sessions/worktrees' || 'plugins' || 'memory':
        pushPage(context, LibraryPage(r, t));
      default:
        showTool(context, r, t.$4, t.$2);
    }
  }

  @override
  Widget build(BuildContext context) {
    final sections = tools.map(
      (k, v) => MapEntry(
        k,
        v
            .where((t) => '${t.$2} ${t.$3}'.toLowerCase().contains(query))
            .toList(),
      ),
    );
    return ListView(
      key: const PageStorageKey('tools'),
      keyboardDismissBehavior: ScrollViewKeyboardDismissBehavior.onDrag,
      padding: const EdgeInsets.fromLTRB(18, 6, 18, 30),
      children: [
        FindBox(
          'Find a tool',
          (v) => setState(() => query = v.trim().toLowerCase()),
        ),
        for (final (i, e) in sections.entries.indexed)
          if (e.value.isNotEmpty) ...[
            BlockTitle(e.key),
            Group([
              for (final tool in e.value)
                LinkRow(
                  tool.$1,
                  tool.$2,
                  () => open(tool),
                  sub: tool.$3,
                  tint: [blue, lilac, mint][i],
                ),
            ]),
          ],
        if (sections.values.every((list) => list.isEmpty))
          const Quiet(
            Icons.search,
            'No tools found',
            'Try a different search.',
          ),
      ],
    );
  }
}

Future<String?> _input(BuildContext context, String title, String hint) async {
  String value = '';
  return showDialog<String>(
    context: context,
    builder: (context) => AlertDialog(
      title: Text(title),
      scrollable: true,
      content: TextField(
        autofocus: true,
        maxLines: 3,
        minLines: 1,
        decoration: InputDecoration(hintText: hint),
        onChanged: (s) => value = s,
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(context),
          child: const Text('Cancel'),
        ),
        FilledButton(
          onPressed: () {
            if (value.trim().isNotEmpty) Navigator.pop(context, value.trim());
          },
          child: const Text('Add'),
        ),
      ],
    ),
  );
}

class RemotePanel extends StatefulWidget {
  const RemotePanel(
    this.remote,
    this.path,
    this.render, {
    super.key,
    this.query = const {},
  });
  final Remote remote;
  final String path;
  final Map<String, String> query;
  final List<Widget> Function(Json, Future<void> Function()) render;
  @override
  State<RemotePanel> createState() => _LoadPanel();
}

class _LoadPanel extends State<RemotePanel> {
  Json? value;
  String? error;
  int serial = 0;
  bool wasConnected = false;
  bool loading = false;
  @override
  void initState() {
    super.initState();
    widget.remote.addListener(changed);
    wasConnected = widget.remote.connected;
    if (wasConnected) reload();
  }

  @override
  void didUpdateWidget(covariant RemotePanel old) {
    super.didUpdateWidget(old);
    if (old.remote != widget.remote) {
      old.remote.removeListener(changed);
      widget.remote.addListener(changed);
      wasConnected = widget.remote.connected;
    }
    if (old.remote != widget.remote ||
        old.path != widget.path ||
        old.query.toString() != widget.query.toString()) {
      value = null;
      reload();
    }
  }

  @override
  void dispose() {
    widget.remote.removeListener(changed);
    super.dispose();
  }

  void changed() {
    if (wasConnected == widget.remote.connected) return;
    wasConnected = widget.remote.connected;
    if (wasConnected) {
      reload();
    } else {
      serial++;
      setState(() {
        value = null;
        error = null;
        loading = false;
      });
    }
  }

  Future<void> reload() async {
    final n = ++serial;
    setState(() {
      error = null;
      loading = true;
    });
    try {
      final v = await widget.remote.get(widget.path, widget.query);
      if (mounted && serial == n) setState(() => value = v);
    } catch (e) {
      if (mounted && serial == n) setState(() => error = describeFailure(e));
    } finally {
      if (mounted && serial == n) setState(() => loading = false);
    }
  }

  @override
  Widget build(BuildContext context) => RefreshIndicator(
    onRefresh: reload,
    child: ListView(
      physics: const AlwaysScrollableScrollPhysics(),
      padding: const EdgeInsets.fromLTRB(18, 8, 18, 28),
      children: [
        if (!widget.remote.connected)
          Quiet(
            Icons.cloud_off_outlined,
            'Waiting for connection',
            widget.remote.status,
            action: TextButton(
              onPressed: widget.remote.connect,
              child: const Text('Reconnect'),
            ),
          )
        else if (error != null)
          Quiet(
            Icons.refresh,
            'Couldn’t load this view',
            error!,
            action: TextButton(onPressed: reload, child: const Text('Retry')),
          )
        else ...[
          if (loading) const LinearProgressIndicator(),
          if (value != null) ...widget.render(value!, reload),
        ],
      ],
    ),
  );
}

List<Json> rows(Json data, String key) =>
    (data[key] as List? ?? []).whereType<Json>().toList();

class AgendaPane extends StatefulWidget {
  const AgendaPane(this.remote, {super.key});
  final Remote remote;
  @override
  State<AgendaPane> createState() => _Agenda();
}

class _Agenda extends State<AgendaPane> {
  bool writing = false;
  Future<void> update(Json params, Future<void> Function() reload) async {
    if (writing) return;
    setState(() => writing = true);
    try {
      await widget.remote.post('/api/agenda/op', params);
      if (mounted) await reload();
    } catch (e) {
      if (mounted) toast(context, describeFailure(e));
    } finally {
      if (mounted) setState(() => writing = false);
    }
  }

  @override
  Widget build(BuildContext context) => RemotePanel(
    widget.remote,
    '/api/agenda',
    query: const {'shape': 'summary', 'window': 'live'},
    (data, reload) {
      final items = rows(data, 'items');
      final open = items
          .where((a) => a['blocked'] != true && a['status'] != 'done')
          .toList();
      final waiting = items.where((a) => a['blocked'] == true).toList();
      return [
        Row(
          children: [
            Expanded(
              child: Text(
                '${data['counts']?['open'] ?? items.length} open  ·  ${data['counts']?['done'] ?? 0} done',
                style: const TextStyle(color: pale, fontSize: 15),
              ),
            ),
            FilledButton.tonalIcon(
              onPressed: writing
                  ? null
                  : () async {
                      final text = await _input(
                        context,
                        'Add to agenda',
                        'What do you want to remember?',
                      );
                      if (text != null && mounted) {
                        await update({
                          'op': 'add',
                          'kind': 'task',
                          'title': text,
                        }, reload);
                      }
                    },
              icon: const Icon(Icons.add, size: 20),
              label: const Text('Add task'),
            ),
          ],
        ),
        if (items.isEmpty)
          const Quiet(
            Icons.calendar_today_outlined,
            'You’re caught up',
            'Add a task or a reminder for later.',
          ),
        for (final section in [open, waiting])
          if (section.isNotEmpty) ...[
            BlockTitle(section == open ? 'Up next' : 'Blocked'),
            Group([
              for (final item in section)
                ListTile(
                  contentPadding: const EdgeInsets.fromLTRB(7, 6, 12, 6),
                  title: Text(
                    field(item, 'title'),
                    maxLines: 3,
                    overflow: TextOverflow.ellipsis,
                  ),
                  subtitle: Text(
                    [
                      field(item, 'kind'),
                      if (item['completable'] == true) 'Ready for review',
                      ...((item['tags'] as List?) ?? []),
                    ].join('  ·  '),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(color: pale),
                  ),
                  leading: IconButton(
                    tooltip: 'Complete task',
                    onPressed:
                        writing ||
                            item['status'] != 'open' ||
                            item['kind'] == 'question'
                        ? null
                        : () async {
                            final ok = await showDialog<bool>(
                              context: context,
                              builder: (context) => AlertDialog(
                                title: const Text('Complete task?'),
                                content: Text(field(item, 'title')),
                                scrollable: true,
                                actions: [
                                  TextButton(
                                    onPressed: () => Navigator.pop(context),
                                    child: const Text('Cancel'),
                                  ),
                                  FilledButton(
                                    onPressed: () =>
                                        Navigator.pop(context, true),
                                    child: const Text('Complete'),
                                  ),
                                ],
                              ),
                            );
                            if (ok == true && mounted) {
                              await update({
                                'op': 'complete',
                                'id': item['id'],
                              }, reload);
                            }
                          },
                    icon: Icon(
                      item['blocked'] == true
                          ? Icons.lock_clock_outlined
                          : Icons.radio_button_unchecked,
                    ),
                  ),
                  onTap: () => showModalBottomSheet<void>(
                    context: context,
                    showDragHandle: true,
                    useSafeArea: true,
                    builder: (context) => SafeArea(
                      child: ListView(
                        shrinkWrap: true,
                        padding: const EdgeInsets.fromLTRB(22, 0, 22, 26),
                        children: [
                          Text(
                            field(item, 'title'),
                            style: Theme.of(context).textTheme.titleLarge,
                          ),
                          const SizedBox(height: 12),
                          Text(
                            '${field(item, 'kind')}  ·  ${field(item, 'status')}',
                          ),
                          const SizedBox(height: 16),
                          RemoteItem(
                            remote: widget.remote,
                            id: field(item, 'id'),
                          ),
                          TextButton(
                            onPressed: () => showTool(
                              context,
                              widget.remote,
                              'agenda',
                              'Agenda',
                            ),
                            child: const Text('Agenda and scheduling'),
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
            ]),
          ],
        const SizedBox(height: 16),
        LinkRow(
          Icons.calendar_month_rounded,
          'All agenda controls',
          () => showTool(context, widget.remote, 'agenda', 'Agenda'),
          sub: 'Schedule, delegate and review history',
        ),
      ];
    },
  );
}

class RemoteItem extends StatefulWidget {
  const RemoteItem({super.key, required this.remote, required this.id});
  final Remote remote;
  final String id;
  @override
  State<RemoteItem> createState() => _Detail();
}

class _Detail extends State<RemoteItem> {
  late final Future<Json> item = widget.remote.get(
    '/api/agenda/items/${Uri.encodeComponent(widget.id)}',
  );
  @override
  Widget build(BuildContext context) => FutureBuilder<Json>(
    future: item,
    builder: (context, snap) {
      if (snap.hasError) return const Text('Details unavailable');
      if (!snap.hasData) return const LinearProgressIndicator();
      final data = snap.data!['item'] as Json? ?? snap.data!;
      return SelectableText(
        [
          field(data, 'body'),
          field(data, 'description'),
          field(data, 'note'),
        ].where((x) => x.isNotEmpty).join('\n'),
        style: const TextStyle(height: 1.4),
      );
    },
  );
}

class FilesPage extends StatefulWidget {
  const FilesPage(
    this.remote, {
    super.key,
    this.selectFolder = false,
    this.initial = '',
  });
  final Remote remote;
  final bool selectFolder;
  final String initial;
  @override
  State<FilesPage> createState() => _Files();
}

class _Files extends State<FilesPage> {
  late String path = widget.initial;
  bool hidden = false;
  String query = '';
  final trail = <String>[];
  void go(String target, {bool back = false}) => setState(() {
    if (!back) trail.add(path);
    path = target;
    query = '';
  });
  @override
  Widget build(BuildContext context) => PopScope(
    canPop: trail.isEmpty,
    onPopInvokedWithResult: (didPop, _) {
      if (!didPop && trail.isNotEmpty) go(trail.removeLast(), back: true);
    },
    child: Scaffold(
      appBar: AppBar(
        title: Text(widget.selectFolder ? 'Choose folder' : 'Files'),
        actions: [
          IconButton(
            icon: Icon(
              hidden ? Icons.visibility : Icons.visibility_off_outlined,
            ),
            tooltip: hidden ? 'Hide hidden files' : 'Show hidden files',
            onPressed: () => setState(() => hidden = !hidden),
          ),
          if (!widget.selectFolder)
            IconButton(
              icon: const Icon(Icons.edit_note_rounded),
              tooltip: 'Full file editor',
              onPressed: () =>
                  showTool(context, widget.remote, 'files/editor', 'Editor'),
            ),
        ],
      ),
      body: SafeArea(
        child: RemotePanel(
          widget.remote,
          '/api/fs/list',
          query: {'path': path},
          (data, reload) {
            final cwd = field(data, 'path');
            final parent = field(data, 'parent');
            final list =
                rows(data, 'entries')
                    .where(
                      (e) =>
                          (!widget.selectFolder || e['is_dir'] == true) &&
                          (hidden || e['hidden'] != true) &&
                          field(e, 'name').toLowerCase().contains(query),
                    )
                    .toList()
                  ..sort(
                    (a, b) => a['is_dir'] == b['is_dir']
                        ? field(a, 'name').toLowerCase().compareTo(
                            field(b, 'name').toLowerCase(),
                          )
                        : a['is_dir'] == true
                        ? -1
                        : 1,
                  );
            return [
              Row(
                children: [
                  IconButton(
                    icon: const Icon(Icons.arrow_upward_rounded),
                    tooltip: 'Parent folder',
                    onPressed: parent.isEmpty || parent == cwd
                        ? null
                        : () => go(parent),
                  ),
                  Expanded(
                    child: SelectableText(
                      cwd,
                      style: const TextStyle(color: pale, fontSize: 13),
                    ),
                  ),
                  IconButton(
                    icon: const Icon(Icons.home_outlined),
                    tooltip: 'Home folder',
                    onPressed: () => go(field(data, 'home')),
                  ),
                ],
              ),
              const SizedBox(height: 10),
              if (widget.selectFolder)
                Padding(
                  padding: const EdgeInsets.only(bottom: 13),
                  child: FilledButton(
                    onPressed: cwd.isEmpty
                        ? null
                        : () => Navigator.pop(context, cwd),
                    child: const Text('Select this folder'),
                  ),
                ),
              FindBox(
                'Filter this folder',
                (v) => setState(() => query = v.trim().toLowerCase()),
                key: ValueKey(cwd),
              ),
              const SizedBox(height: 14),
              if (list.isEmpty)
                const Quiet(
                  Icons.folder_open,
                  'No matches',
                  'Try another folder or show hidden files.',
                ),
              if (data['truncated'] == true)
                const Text('Showing a partial list. Open the editor for more.'),
              for (final e in list)
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: Icon(
                    e['is_dir'] == true
                        ? Icons.folder_rounded
                        : Icons.description_outlined,
                    color: e['is_dir'] == true ? blue : pale,
                  ),
                  title: Text(
                    field(e, 'name'),
                    maxLines: 2,
                    overflow: TextOverflow.ellipsis,
                  ),
                  trailing: const Icon(Icons.chevron_right_rounded, size: 20),
                  onTap: () {
                    if (e['is_dir'] == true) {
                      go(field(e, 'path'));
                    } else {
                      pushPage(context, FilePreview(widget.remote, e));
                    }
                  },
                ),
            ];
          },
        ),
      ),
    ),
  );
}

class FilePreview extends StatefulWidget {
  const FilePreview(this.remote, this.file, {super.key});
  final Remote remote;
  final Json file;
  @override
  State<FilePreview> createState() => _FilePreview();
}

class _FilePreview extends State<FilePreview> {
  final draft = TextEditingController();
  String? baseline, revision, problem;
  bool bom = false, saving = false, editing = false;
  bool get dirty => baseline != null && draft.text != baseline;
  String get path => field(widget.file, 'path');
  @override
  void initState() {
    super.initState();
    load();
  }

  @override
  void dispose() {
    draft.dispose();
    super.dispose();
  }

  Future<void> load() async {
    try {
      final file = await widget.remote.previewFile(path);
      if (!mounted) return;
      setState(() {
        baseline = draft.text = file.content;
        bom = file.bom;
        revision = file.revision;
      });
    } catch (e) {
      if (mounted) setState(() => problem = describeFailure(e));
    }
  }

  Future<void> save() async {
    if (!dirty || saving || revision == null) return;
    setState(() {
      saving = true;
      problem = null;
    });
    final content = draft.text;
    try {
      final updated = await widget.remote.post('/api/fs/write', {
        'path': path,
        'expected_sha256': revision,
        'content': bom ? '\uFEFF$content' : content,
      });
      if (!mounted) return;
      final next = field(updated, 'sha256');
      if (next.isEmpty) {
        throw const PhoneError(
          'Couldn’t confirm the save. Check the file before trying again.',
        );
      }
      setState(() {
        revision = next;
        baseline = content;
        editing = false;
      });
      toast(context, 'Saved on ${widget.remote.computer.label}');
    } catch (e) {
      if (mounted) setState(() => problem = describeFailure(e));
    } finally {
      if (mounted) setState(() => saving = false);
    }
  }

  Future<void> leave() async {
    if (saving) return;
    final ok = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('Discard unsaved changes?'),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Keep editing'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('Discard'),
          ),
        ],
      ),
    );
    if (ok == true && mounted) Navigator.pop(context);
  }

  @override
  Widget build(BuildContext context) => PopScope(
    canPop: !dirty && !saving,
    onPopInvokedWithResult: (didPop, _) {
      if (!didPop && dirty) leave();
    },
    child: Scaffold(
      appBar: AppBar(
        title: Text(
          field(widget.file, 'name'),
          overflow: TextOverflow.ellipsis,
        ),
        actions: [
          if (revision != null && !editing)
            IconButton(
              tooltip: 'Edit',
              icon: const Icon(Icons.edit_outlined),
              onPressed: () => setState(() => editing = true),
            ),
          if (editing)
            TextButton(
              onPressed: !dirty || saving ? null : save,
              child: Text(saving ? 'Saving…' : 'Save'),
            ),
        ],
      ),
      body: SafeArea(
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 8),
              child: SelectableText(
                path,
                style: const TextStyle(fontSize: 12, color: pale),
              ),
            ),
            const Divider(height: 1),
            if (problem != null)
              Padding(
                padding: const EdgeInsets.all(14),
                child: Text(problem!, style: const TextStyle(color: gold)),
              ),
            if (baseline == null && problem != null)
              TextButton(
                onPressed: () => showTool(
                  context,
                  widget.remote,
                  'files/editor',
                  'File editor',
                ),
                child: const Text('Open full editor'),
              ),
            if (baseline == null && problem == null)
              const LinearProgressIndicator(),
            if (baseline != null)
              Expanded(
                child: TextField(
                  controller: draft,
                  readOnly: !editing || saving,
                  expands: true,
                  minLines: null,
                  maxLines: null,
                  autocorrect: false,
                  enableSuggestions: false,
                  smartQuotesType: SmartQuotesType.disabled,
                  smartDashesType: SmartDashesType.disabled,
                  textAlignVertical: TextAlignVertical.top,
                  onChanged: (_) => setState(() {}),
                  decoration: const InputDecoration(
                    filled: false,
                    hintText: 'Empty file',
                    border: InputBorder.none,
                  ),
                  style: const TextStyle(
                    fontFamily: 'monospace',
                    height: 1.5,
                    fontSize: 13,
                  ),
                ),
              ),
          ],
        ),
      ),
    ),
  );
}

void openProjects(BuildContext context, Remote remote) {
  final paths = remote.state.sessions.values
      .map((e) => e.project)
      .where((e) => e.isNotEmpty)
      .toSet();
  pushPage(
    context,
    Scaffold(
      appBar: AppBar(title: const Text('Recent projects')),
      body: SafeArea(
        child: ListView(
          padding: const EdgeInsets.all(18),
          children: [
            Group([
              for (final path in paths)
                LinkRow(
                  Icons.folder_outlined,
                  path.split(RegExp(r'[/\\]')).last,
                  () => pushPage(context, FilesPage(remote, initial: path)),
                  sub: path,
                  tint: blue,
                ),
            ]),
            LinkRow(
              Icons.folder_open,
              'Browse computer',
              () => pushPage(context, FilesPage(remote)),
            ),
          ],
        ),
      ),
    ),
  );
}

class LibraryPage extends StatefulWidget {
  const LibraryPage(this.remote, this.tool, {super.key});
  final Remote remote;
  final Tool tool;
  @override
  State<LibraryPage> createState() => _Library();
}

class _Library extends State<LibraryPage> {
  String term = '';
  Timer? timer;
  final busy = <String>{};
  @override
  void dispose() {
    timer?.cancel();
    super.dispose();
  }

  Future<void> toggle(Json plugin, Future<void> Function() reload) async {
    final id = field(plugin, 'id');
    final enable = plugin['enabled'] != true;
    final ok = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(
          '${enable ? 'Enable' : 'Disable'} ${field(plugin, 'display_name')}?',
        ),
        content: Text(
          'This changes the plugin on ${widget.remote.computer.label}.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Cancel'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(context, true),
            child: Text(enable ? 'Enable' : 'Disable'),
          ),
        ],
      ),
    );
    if (!mounted || ok != true || busy.contains(id)) return;
    setState(() => busy.add(id));
    try {
      await widget.remote.post('/api/plugins/${Uri.encodeComponent(id)}', {
        'enabled': enable,
      });
      if (mounted) await reload();
    } catch (e) {
      if (mounted) toast(context, describeFailure(e));
    } finally {
      if (mounted) setState(() => busy.remove(id));
    }
  }

  @override
  Widget build(BuildContext context) {
    final tool = widget.tool;
    final memory = tool.$4 == 'memory', plugins = tool.$4 == 'plugins';
    final key = memory
        ? 'results'
        : plugins
        ? 'plugins'
        : 'worktrees';
    return Scaffold(
      appBar: AppBar(
        title: Text(tool.$2),
        actions: [
          IconButton(
            onPressed: () => showTool(context, widget.remote, tool.$4, tool.$2),
            tooltip: 'All controls',
            icon: const Icon(Icons.tune_rounded),
          ),
        ],
      ),
      body: SafeArea(
        child: Column(
          children: [
            if (memory)
              Padding(
                padding: const EdgeInsets.symmetric(
                  horizontal: 18,
                  vertical: 8,
                ),
                child: FindBox('Search memories', (s) {
                  timer?.cancel();
                  timer = Timer(const Duration(milliseconds: 380), () {
                    if (mounted) setState(() => term = s.trim());
                  });
                }),
              ),
            Expanded(
              child: RemotePanel(
                widget.remote,
                memory ? '/api/memory/search' : '/api/$key',
                query: memory
                    ? {'q': term, 'candidates': 'true', 'limit': '50'}
                    : const {},
                (data, reload) {
                  final list = rows(data, key);
                  return [
                    if (list.isEmpty)
                      Quiet(
                        tool.$1,
                        'Nothing here yet',
                        memory
                            ? 'Try a different search or add a memory.'
                            : 'Open all controls to get started.',
                      ),
                    if (key == 'worktrees' && data['summary'] is Json)
                      Padding(
                        padding: const EdgeInsets.all(12),
                        child: Text(
                          "${data['summary']['active']} active  ·  ${data['summary']['dirty']} with changes",
                        ),
                      ),
                    if (list.isNotEmpty)
                      Group([
                        for (final entry in list)
                          if (plugins)
                            SwitchListTile.adaptive(
                              value: entry['enabled'] == true,
                              title: Text(field(entry, 'display_name')),
                              subtitle: Text(
                                field(entry, 'summary'),
                                maxLines: 3,
                                overflow: TextOverflow.ellipsis,
                              ),
                              onChanged: busy.contains(field(entry, 'id'))
                                  ? null
                                  : (_) => toggle(entry, reload),
                            )
                          else
                            ExpansionTile(
                              title: Text(
                                memory
                                    ? field(entry, 'statement')
                                    : field(entry, 'branch').isEmpty
                                    ? field(entry, 'path')
                                    : field(entry, 'branch'),
                                maxLines: 3,
                                overflow: TextOverflow.ellipsis,
                              ),
                              subtitle: Text(
                                memory
                                    ? field(entry, 'status')
                                    : field(entry, 'path'),
                                maxLines: 1,
                                overflow: TextOverflow.ellipsis,
                              ),
                              expandedAlignment: Alignment.centerLeft,
                              childrenPadding: const EdgeInsets.all(16),
                              children: [
                                SelectableText(
                                  memory
                                      ? field(entry, 'statement')
                                      : field(entry, 'path'),
                                ),
                                if (!memory && field(entry, 'path').isNotEmpty)
                                  TextButton(
                                    onPressed: () => pushPage(
                                      context,
                                      FilesPage(
                                        widget.remote,
                                        initial: field(entry, 'path'),
                                      ),
                                    ),
                                    child: const Text('Browse folder'),
                                  ),
                              ],
                            ),
                      ]),
                    const SizedBox(height: 18),
                    OutlinedButton(
                      onPressed: () =>
                          showTool(context, widget.remote, tool.$4, tool.$2),
                      child: Text(
                        memory
                            ? 'Add or review memories'
                            : plugins
                            ? 'All plugin settings'
                            : 'Manage worktrees',
                      ),
                    ),
                  ];
                },
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class UsagePage extends StatelessWidget {
  const UsagePage(this.remote, {super.key});
  final Remote remote;
  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: const Text('Usage')),
    body: SafeArea(
      child: ListenableBuilder(
        listenable: remote,
        builder: (context, _) {
          final sessions = remote.state.sessions.values;
          final totals = <String, int>{};
          double cost = 0;
          int priced = 0;
          for (final s in sessions) {
            final agent = labelFor(s.agent);
            totals[agent] = (totals[agent] ?? 0) + s.tokens;
            if (s.cost != null) {
              cost += s.cost!;
              priced++;
            }
          }
          final total = totals.values.fold(0, (n, v) => n + v);
          final order = totals.entries.toList()
            ..sort((a, b) => b.value.compareTo(a.value));
          return RefreshIndicator(
            onRefresh: remote.refresh,
            child: ListView(
              physics: const AlwaysScrollableScrollPhysics(),
              padding: const EdgeInsets.all(18),
              children: [
                Text(
                  'From ${sessions.length} loaded sessions',
                  style: const TextStyle(color: pale),
                ),
                const SizedBox(height: 12),
                Text(
                  '${shortNumber(total)} tokens',
                  style: const TextStyle(
                    fontSize: 32,
                    fontWeight: FontWeight.w700,
                  ),
                ),
                if (priced > 0)
                  Text(
                    'Estimated USD ${cost.toStringAsFixed(2)} across $priced priced sessions',
                    style: const TextStyle(color: pale),
                  ),
                const BlockTitle('By agent'),
                Group([
                  for (final item in order)
                    Padding(
                      padding: const EdgeInsets.all(16),
                      child: Column(
                        children: [
                          Row(
                            children: [
                              AgentMark(item.key, size: 34),
                              const SizedBox(width: 12),
                              Expanded(child: Text(item.key)),
                              Text(shortNumber(item.value)),
                            ],
                          ),
                          const SizedBox(height: 10),
                          LinearProgressIndicator(
                            value: item.value / math.max(1, total),
                            color: agents[canonical(item.key)]?.$3 ?? lilac,
                            backgroundColor: edge,
                            borderRadius: BorderRadius.circular(8),
                          ),
                        ],
                      ),
                    ),
                ]),
                const SizedBox(height: 20),
                FilledButton.tonal(
                  onPressed: () => showTool(context, remote, 'stats', 'Usage'),
                  child: const Text('All usage and limits'),
                ),
              ],
            ),
          );
        },
      ),
    ),
  );
}
