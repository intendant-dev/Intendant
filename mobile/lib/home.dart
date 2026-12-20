part of 'sessions.dart';

class Sessions extends StatefulWidget {
  const Sessions(this.remote, {super.key});
  final Remote remote;
  @override
  State<Sessions> createState() => _SessionsState();
}

class _SessionsState extends State<Sessions> {
  int index = 0, filter = 0;
  String query = '';
  Remote get remote => widget.remote;
  void select(int tab) {
    FocusScope.of(context).unfocus();
    setState(() {
      index = tab;
      query = '';
      filter = 0;
    });
  }

  void newTask() => pushPage(context, Conversation(remote, null));
  Widget sessionTile(Session s) {
    final status = remote.state.pending.values.any((r) => r.session == s.id)
        ? 'Waiting'
        : s.live
        ? (s.phase.isEmpty ? 'Live' : s.phase)
        : '';
    return InkWell(
      onTap: () => pushPage(context, Conversation(remote, s)),
      child: Padding(
        padding: const EdgeInsets.fromLTRB(13, 16, 14, 16),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            AgentMark(s.agent),
            const SizedBox(width: 12),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Expanded(
                        child: Text(
                          s.title,
                          maxLines: 2,
                          overflow: TextOverflow.ellipsis,
                          style: const TextStyle(
                            fontSize: 16,
                            fontWeight: FontWeight.w600,
                            height: 1.25,
                          ),
                        ),
                      ),
                      if (!s.live && s.updated != null) ...[
                        const SizedBox(width: 8),
                        Text(
                          age(s.updated),
                          style: const TextStyle(fontSize: 12, color: pale),
                        ),
                      ],
                    ],
                  ),
                  const SizedBox(height: 6),
                  Text(
                    [
                      labelFor(s.agent),
                      if (s.folder.isNotEmpty) s.folder,
                    ].join('  ·  '),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(color: pale, fontSize: 13),
                  ),
                  if (status.isNotEmpty || (s.live && s.delta.isNotEmpty)) ...[
                    const SizedBox(height: 7),
                    Row(
                      children: [
                        Icon(
                          Icons.circle,
                          size: 7,
                          color: status == 'Waiting' ? gold : mint,
                        ),
                        const SizedBox(width: 6),
                        Flexible(
                          child: Text(
                            status,
                            overflow: TextOverflow.ellipsis,
                            style: TextStyle(
                              color: status == 'Waiting' ? gold : mint,
                              fontSize: 13,
                              fontWeight: FontWeight.w600,
                            ),
                          ),
                        ),
                        if (s.delta.isNotEmpty)
                          Expanded(
                            child: Text(
                              '  ${s.delta.trim()}',
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: const TextStyle(color: pale, fontSize: 12),
                            ),
                          ),
                      ],
                    ),
                  ] else if (index == 1 &&
                      s.summary.isNotEmpty &&
                      s.summary != s.title) ...[
                    const SizedBox(height: 6),
                    Text(
                      s.summary,
                      style: const TextStyle(fontSize: 13, color: pale),
                      maxLines: 2,
                      overflow: TextOverflow.ellipsis,
                    ),
                  ],
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget overview() {
    final state = remote.state;
    final live = state.sessions.values.where((s) => s.live).toList();
    final recent = state.sessions.values.where((s) => !s.live).toList();
    final attention = state.pending.values.toList();
    return RefreshIndicator(
      onRefresh: remote.refresh,
      child: ListView(
        key: const PageStorageKey('home'),
        padding: const EdgeInsets.fromLTRB(18, 8, 18, 28),
        physics: const AlwaysScrollableScrollPhysics(),
        children: [
          Container(
            padding: const EdgeInsets.all(18),
            decoration: BoxDecoration(
              gradient: const LinearGradient(
                begin: Alignment.topLeft,
                end: Alignment.bottomRight,
                colors: [Color(0xff292f54), Color(0xff1a1d31)],
              ),
              border: Border.all(color: const Color(0xff383e64)),
              borderRadius: BorderRadius.circular(23),
            ),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Row(
                  children: [
                    const Icon(Icons.computer_rounded, color: lilac, size: 21),
                    const SizedBox(width: 9),
                    Expanded(
                      child: Text(
                        remote.computer.label,
                        style: const TextStyle(
                          fontWeight: FontWeight.w600,
                          fontSize: 16,
                        ),
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                      ),
                    ),
                    Icon(
                      Icons.circle,
                      color: remote.connected ? mint : gold,
                      size: 8,
                    ),
                    const SizedBox(width: 6),
                    Text(
                      remote.status,
                      style: TextStyle(
                        color: remote.connected ? mint : gold,
                        fontWeight: FontWeight.w600,
                        fontSize: 12,
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 20),
                Row(
                  children: [
                    metric(live.length, 'Live sessions', () => select(1)),
                    Container(height: 38, width: 1, color: Colors.white12),
                    metric(
                      attention.length,
                      'To review',
                      () => showInbox(context, remote),
                      highlight: attention.isNotEmpty,
                    ),
                    Container(height: 38, width: 1, color: Colors.white12),
                    metric(
                      state.sessions.values
                          .map((s) => s.project)
                          .where((s) => s.isNotEmpty)
                          .toSet()
                          .length,
                      'Projects',
                      () => openProjects(context, remote),
                    ),
                  ],
                ),
                const SizedBox(height: 20),
                FilledButton.icon(
                  style: FilledButton.styleFrom(
                    minimumSize: const Size(0, 48),
                    backgroundColor: lilac,
                    foregroundColor: ink,
                  ),
                  onPressed: remote.connected ? newTask : remote.connect,
                  icon: Icon(
                    remote.connected
                        ? Icons.add_rounded
                        : Icons.refresh_rounded,
                  ),
                  label: Text(remote.connected ? 'New task' : 'Reconnect'),
                ),
              ],
            ),
          ),
          if (state.banner != null || remote.error != null)
            Padding(
              padding: const EdgeInsets.only(top: 12),
              child: Text(
                remote.error ?? state.banner!,
                style: const TextStyle(color: gold),
              ),
            ),
          if (attention.isNotEmpty) ...[
            BlockTitle(
              'Needs you',
              link: attention.length > 2 ? 'All ${attention.length}' : null,
              onTap: () => showInbox(context, remote),
            ),
            for (final a in attention.take(2))
              _Request(remote, a, key: ObjectKey(a)),
          ],
          const SizedBox(height: 14),
          Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              quick(
                Icons.folder_outlined,
                'Files',
                blue,
                () => pushPage(context, FilesPage(remote)),
              ),
              quick(
                Icons.terminal_rounded,
                'Terminal',
                mint,
                () => showTool(context, remote, 'terminal/shell', 'Terminal'),
              ),
              quick(
                Icons.desktop_windows_outlined,
                'Display',
                lilac,
                () => showTool(context, remote, 'displays', 'Live display'),
              ),
              quick(
                Icons.insights_rounded,
                'Usage',
                gold,
                () => pushPage(context, UsagePage(remote)),
              ),
            ],
          ),
          if (live.isNotEmpty) ...[
            BlockTitle('Live now', link: 'View all', onTap: () => select(1)),
            Group(live.take(4).map(sessionTile).toList()),
          ],
          if (recent.isNotEmpty) ...[
            BlockTitle(
              'Recent sessions',
              link: 'View all',
              onTap: () => select(1),
            ),
            Group(recent.take(4).map(sessionTile).toList()),
          ],
          if (remote.connected && state.sessions.isEmpty)
            const Quiet(
              Icons.chat_bubble_outline_rounded,
              'Ready for your first task',
              'Choose an agent and a folder on this computer to get started.',
            ),
          const BlockTitle('On this computer'),
          Group([
            LinkRow(
              Icons.manage_accounts_outlined,
              'Agent accounts',
              () => select(4),
              sub: 'Sign in and manage agents',
            ),
            LinkRow(
              Icons.space_dashboard_outlined,
              'Full dashboard',
              () => _dashboard(context, remote),
              tint: mint,
            ),
          ]),
        ],
      ),
    );
  }

  Widget metric(
    int count,
    String label,
    VoidCallback action, {
    bool highlight = false,
  }) => Expanded(
    child: Semantics(
      button: true,
      child: GestureDetector(
        behavior: HitTestBehavior.opaque,
        onTap: action,
        child: Column(
          children: [
            Text(
              '$count',
              style: TextStyle(
                color: highlight ? gold : Colors.white,
                fontSize: 29,
                fontWeight: FontWeight.w700,
                letterSpacing: -1,
              ),
            ),
            Text(
              label,
              textAlign: TextAlign.center,
              style: const TextStyle(color: Color(0xffc3c7df), fontSize: 12),
            ),
          ],
        ),
      ),
    ),
  );

  Widget quick(IconData icon, String label, Color tint, VoidCallback action) =>
      Expanded(
        child: InkWell(
          borderRadius: BorderRadius.circular(15),
          onTap: action,
          child: Padding(
            padding: const EdgeInsets.symmetric(vertical: 7),
            child: Column(
              children: [
                TileIcon(icon, color: tint, size: 46),
                const SizedBox(height: 6),
                Text(
                  label,
                  textAlign: TextAlign.center,
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w500,
                  ),
                ),
              ],
            ),
          ),
        ),
      );

  Widget allSessions() {
    final items =
        remote.state.sessions.values
            .where(
              (s) =>
                  '${s.title} ${s.task} ${s.agent} ${labelFor(s.agent)} ${s.model} ${s.project}'
                      .toLowerCase()
                      .contains(query) &&
                  (filter == 0 ||
                      filter == 1 && s.live ||
                      filter == 2 && !s.live),
            )
            .toList()
          ..sort(
            (a, b) => a.live != b.live
                ? (a.live ? -1 : 1)
                : (b.updated?.millisecondsSinceEpoch ?? 0).compareTo(
                    a.updated?.millisecondsSinceEpoch ?? 0,
                  ),
          );
    return RefreshIndicator(
      onRefresh: remote.refresh,
      child: ListView(
        key: const PageStorageKey('sessions'),
        keyboardDismissBehavior: ScrollViewKeyboardDismissBehavior.onDrag,
        padding: const EdgeInsets.fromLTRB(18, 6, 18, 102),
        physics: const AlwaysScrollableScrollPhysics(),
        children: [
          FindBox(
            'Find a task, project or agent',
            (s) => setState(() => query = s.trim().toLowerCase()),
          ),
          const SizedBox(height: 10),
          Wrap(
            spacing: 7,
            runSpacing: 4,
            children: [
              for (final (i, label) in ['All', 'Live', 'History'].indexed)
                ChoiceChip(
                  showCheckmark: false,
                  label: Text(label),
                  selected: filter == i,
                  onSelected: (_) => setState(() => filter = i),
                ),
            ],
          ),
          const SizedBox(height: 12),
          if (items.isNotEmpty)
            Group(items.map(sessionTile).toList())
          else
            const Quiet(
              Icons.search_rounded,
              'No matching sessions',
              'Try a different search or filter.',
            ),
          TextButton.icon(
            onPressed: () =>
                showTool(context, remote, 'sessions/deep', 'Search messages'),
            icon: const Icon(Icons.manage_search),
            label: const Text('Search all messages'),
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: remote,
    builder: (context, _) {
      final n = remote.state.pending.length;
      return Scaffold(
        appBar: AppBar(
          leading: IconButton(
            tooltip: 'Computers',
            icon: const Icon(Icons.devices_rounded),
            onPressed: () => Navigator.maybePop(context),
          ),
          titleSpacing: 0,
          title: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                const [
                  'Home',
                  'Sessions',
                  'Agenda',
                  'Tools',
                  'Settings',
                ][index],
                style: const TextStyle(
                  fontSize: 23,
                  letterSpacing: -.7,
                  fontWeight: FontWeight.w700,
                ),
              ),
              if (index != 0)
                Text(
                  '${remote.computer.label}  ·  ${remote.status}',
                  style: const TextStyle(fontSize: 12, color: pale),
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                ),
            ],
          ),
          actions: [
            IconButton(
              tooltip: 'Inbox',
              onPressed: () => showInbox(context, remote),
              icon: Badge(
                isLabelVisible: n > 0,
                label: Text('$n'),
                backgroundColor: gold,
                textColor: ink,
                child: const Icon(Icons.notifications_none_rounded),
              ),
            ),
            IconButton(
              tooltip: 'Full dashboard',
              icon: const Icon(Icons.space_dashboard_outlined),
              onPressed: () => _dashboard(context, remote),
            ),
          ],
        ),
        body: SafeArea(
          top: false,
          bottom: false,
          child: Center(
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 780),
              child: switch (index) {
                0 => overview(),
                1 => allSessions(),
                2 => AgendaPane(remote),
                3 => ToolsPane(remote),
                _ => ComputerSettings(remote, embedded: true),
              },
            ),
          ),
        ),
        floatingActionButton: index == 1 && remote.connected
            ? FloatingActionButton.extended(
                onPressed: newTask,
                icon: const Icon(Icons.add),
                label: const Text('New task'),
              )
            : null,
        bottomNavigationBar: NavigationBar(
          height: 70,
          indicatorColor: const Color(0xff343856),
          backgroundColor: const Color(0xff14161e),
          selectedIndex: index,
          onDestinationSelected: select,
          destinations: const [
            NavigationDestination(
              icon: Icon(Icons.home_outlined),
              selectedIcon: Icon(Icons.home_rounded, color: lilac),
              label: 'Home',
            ),
            NavigationDestination(
              icon: Icon(Icons.chat_bubble_outline_rounded),
              selectedIcon: Icon(Icons.chat_bubble_rounded, color: lilac),
              label: 'Sessions',
            ),
            NavigationDestination(
              icon: Icon(Icons.calendar_today_outlined),
              selectedIcon: Icon(Icons.calendar_month, color: lilac),
              label: 'Agenda',
            ),
            NavigationDestination(
              icon: Icon(Icons.grid_view_outlined),
              selectedIcon: Icon(Icons.grid_view_rounded, color: lilac),
              label: 'Tools',
            ),
            NavigationDestination(
              icon: Icon(Icons.settings_outlined),
              selectedIcon: Icon(Icons.settings_rounded, color: lilac),
              label: 'Settings',
            ),
          ],
        ),
      );
    },
  );
}

void showInbox(BuildContext context, Remote remote) => pushPage(
  context,
  Scaffold(
    appBar: AppBar(title: const Text('Inbox')),
    body: ListenableBuilder(
      listenable: remote,
      builder: (context, _) => ListView(
        padding: const EdgeInsets.all(18),
        children: [
          if (remote.state.pending.isEmpty)
            Quiet(
              Icons.done_all_rounded,
              remote.connected ? 'All caught up' : 'Waiting for connection',
              remote.connected
                  ? 'Approvals and questions will appear here.'
                  : 'Reconnect to see current requests.',
            ),
          for (final item in remote.state.pending.values)
            _Request(remote, item, key: ObjectKey(item)),
        ],
      ),
    ),
  ),
);
