import 'package:material_ui/material_ui.dart';

import 'remote.dart';
import 'workspace.dart';

const ink = Color(0xff0e1016);
const tile = Color(0xff191c25);
const edge = Color(0xff2b2e3a);
const pale = Color(0xffaeb4c6);
const lilac = Color(0xffadb4ff);
const mint = Color(0xff79dcba);
const gold = Color(0xffffc780);
const blue = Color(0xff88c9ff);
const rose = Color(0xffff9eac);

const agents = <String, (String, String, Color)>{
  'codex': ('Codex', 'Cx', mint),
  'claude-code': ('Claude Code', 'Cl', Color(0xffffaa85)),
  'agy': ('Antigravity', 'Ag', blue),
  'kimi': ('Kimi Code', 'K', lilac),
  'pi': ('Pi', 'π', gold),
  'internal': ('Intendant', 'I', lilac),
};

String canonical(String agent) => switch (agent.toLowerCase()) {
  'claude' || 'claude code' => 'claude-code',
  'antigravity' || 'antigravity-cli' || 'antigravity cli' => 'agy',
  'kimi-code' || 'kimi code' => 'kimi',
  '' || 'intendant' => 'internal',
  _ => agent.toLowerCase(),
};

String labelFor(String agent) => agents[canonical(agent)]?.$1 ?? agent;
String shortNumber(int value) => value >= 1000000
    ? '${(value / 1000000).toStringAsFixed(1)}M'
    : value >= 1000
    ? '${(value / 1000).toStringAsFixed(1)}k'
    : value.toString();
String age(DateTime? date) {
  if (date == null) return '';
  final d = DateTime.now().difference(date);
  return d.inSeconds < 60
      ? 'Now'
      : d.inHours < 1
      ? '${d.inMinutes}m'
      : d.inDays < 1
      ? '${d.inHours}h'
      : d.inDays < 7
      ? '${d.inDays}d'
      : '${date.month}/${date.day}';
}

class AgentMark extends StatelessWidget {
  const AgentMark(this.agent, {super.key, this.size = 42});
  final String agent;
  final double size;
  @override
  Widget build(BuildContext context) {
    final item = agents[canonical(agent)] ?? (agent, '•', pale);
    return ExcludeSemantics(
      child: Container(
        height: size,
        width: size,
        alignment: Alignment.center,
        decoration: BoxDecoration(
          color: item.$3.withValues(alpha: .11),
          borderRadius: BorderRadius.circular(size * .31),
        ),
        child: Text(
          item.$2,
          style: TextStyle(
            fontSize: size * .41,
            fontWeight: FontWeight.w700,
            color: item.$3,
            letterSpacing: -.7,
          ),
          textScaler: TextScaler.noScaling,
        ),
      ),
    );
  }
}

class TileIcon extends StatelessWidget {
  const TileIcon(this.icon, {super.key, this.color = lilac, this.size = 40});
  final IconData icon;
  final Color color;
  final double size;
  @override
  Widget build(BuildContext context) => Container(
    width: size,
    height: size,
    alignment: Alignment.center,
    decoration: BoxDecoration(
      color: color.withValues(alpha: .12),
      borderRadius: BorderRadius.circular(13),
    ),
    child: Icon(icon, size: size * .53, color: color),
  );
}

class Group extends StatelessWidget {
  const Group(this.children, {super.key});
  final List<Widget> children;
  @override
  Widget build(BuildContext context) => Material(
    color: tile,
    clipBehavior: Clip.antiAlias,
    borderRadius: BorderRadius.circular(20),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        for (final (i, child) in children.indexed) ...[
          if (i != 0)
            const Divider(height: 1, indent: 18, endIndent: 18, color: edge),
          child,
        ],
      ],
    ),
  );
}

class BlockTitle extends StatelessWidget {
  const BlockTitle(this.label, {super.key, this.link, this.onTap});
  final String label;
  final String? link;
  final VoidCallback? onTap;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.fromLTRB(2, 18, 0, 7),
    child: Row(
      children: [
        Expanded(
          child: Semantics(
            header: true,
            child: Text(
              label,
              style: const TextStyle(
                fontWeight: FontWeight.w700,
                fontSize: 18,
                letterSpacing: -.35,
              ),
            ),
          ),
        ),
        if (link != null) TextButton(onPressed: onTap, child: Text(link!)),
      ],
    ),
  );
}

class LinkRow extends StatelessWidget {
  const LinkRow(
    this.icon,
    this.label,
    this.action, {
    super.key,
    this.sub,
    this.tint = lilac,
    this.trailing,
  });
  final String label;
  final IconData icon;
  final VoidCallback action;
  final String? sub;
  final Color tint;
  final Widget? trailing;
  @override
  Widget build(BuildContext context) => ListTile(
    minTileHeight: 64,
    contentPadding: const EdgeInsets.symmetric(horizontal: 15, vertical: 3),
    leading: TileIcon(icon, color: tint),
    title: Text(
      label,
      style: const TextStyle(fontSize: 16, fontWeight: FontWeight.w600),
    ),
    subtitle: sub == null
        ? null
        : Text(
            sub!,
            maxLines: 2,
            overflow: TextOverflow.ellipsis,
            style: const TextStyle(fontSize: 13, color: pale),
          ),
    trailing: trailing ?? const Icon(Icons.chevron_right_rounded, color: pale),
    onTap: action,
  );
}

class Quiet extends StatelessWidget {
  const Quiet(this.icon, this.title, this.detail, {super.key, this.action});
  final IconData icon;
  final String title, detail;
  final Widget? action;
  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.symmetric(vertical: 32, horizontal: 18),
    child: Column(
      children: [
        TileIcon(icon, size: 52),
        const SizedBox(height: 14),
        Text(
          title,
          textAlign: TextAlign.center,
          style: const TextStyle(fontSize: 18, fontWeight: FontWeight.w600),
        ),
        const SizedBox(height: 6),
        Text(
          detail,
          textAlign: TextAlign.center,
          style: const TextStyle(height: 1.45, color: pale),
        ),
        if (action != null) ...[const SizedBox(height: 12), action!],
      ],
    ),
  );
}

class FindBox extends StatelessWidget {
  const FindBox(this.hint, this.change, {super.key, this.autofocus = false});
  final String hint;
  final ValueChanged<String> change;
  final bool autofocus;
  @override
  Widget build(BuildContext context) => TextField(
    autofocus: autofocus,
    onChanged: change,
    textInputAction: TextInputAction.search,
    decoration: InputDecoration(
      hintText: hint,
      filled: true,
      fillColor: tile,
      prefixIcon: const Icon(Icons.search_rounded, color: pale),
      border: const OutlineInputBorder(
        borderSide: BorderSide.none,
        borderRadius: BorderRadius.all(Radius.circular(16)),
      ),
    ),
  );
}

void pushPage(BuildContext context, Widget page) {
  Navigator.push(context, MaterialPageRoute(builder: (_) => page));
}

void showTool(BuildContext context, Remote remote, String route, String title) {
  pushPage(context, Workspace(remote.computer, route: route, title: title));
}

void toast(BuildContext context, String message) {
  ScaffoldMessenger.of(context)
    ..hideCurrentSnackBar()
    ..showSnackBar(
      SnackBar(content: Text(message), behavior: SnackBarBehavior.floating),
    );
}
