import 'dart:math' as math;

import 'package:material_ui/material_ui.dart';

import 'kit.dart';
import 'remote.dart';

void showQuestion(BuildContext context, Remote remote, Pending item) {
  pushPage(context, _Question(remote, item));
}

class _Question extends StatefulWidget {
  const _Question(this.remote, this.item);
  final Remote remote;
  final Pending item;
  @override
  State<_Question> createState() => _Answers();
}

class _Answers extends State<_Question> {
  final choices = <String, Set<String>>{};
  final text = <String, String>{};
  String? problem;
  int maximum(Json q) {
    final count = (q['options'] as List? ?? []).length;
    final limit =
        q['pick_max'] as int? ?? (q['multi_select'] == true ? count : 1);
    return limit.clamp(1, math.max(1, count));
  }

  void answer(bool skip) {
    final answers = <String, String>{};
    final selections = <String, List<String>>{};
    if (!skip) {
      for (final q in widget.item.questions) {
        final key = field(q, 'question');
        final typed = text[key]?.trim() ?? '';
        final picks = choices[key]?.toList() ?? [];
        if (typed.isEmpty &&
            picks.length < math.min(q['pick_min'] as int? ?? 1, maximum(q))) {
          setState(() => problem = 'Please answer “$key” before sending.');
          return;
        }
        if (typed.isEmpty && picks.isEmpty) continue;
        answers[key] = typed.isEmpty ? picks.join(', ') : typed;
        selections[key] = typed.isEmpty ? picks : [typed];
      }
    }
    try {
      widget.remote.decide(
        widget.item,
        !skip,
        answers: skip ? null : answers,
        selections: skip ? null : selections,
      );
      Navigator.pop(context);
    } catch (e) {
      setState(() => problem = e.toString());
    }
  }

  Widget form(Json q) {
    final key = field(q, 'question');
    final picks = choices.putIfAbsent(key, () => {});
    final options = q['options'] as List? ?? [];
    final limit = maximum(q);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(
          key,
          style: const TextStyle(
            fontSize: 20,
            height: 1.32,
            fontWeight: FontWeight.w600,
          ),
        ),
        if (limit > 1)
          Text('Choose up to $limit', style: const TextStyle(color: pale)),
        const SizedBox(height: 14),
        if (options.isNotEmpty)
          Group([
            for (final o in options)
              Builder(
                builder: (context) {
                  final label = o is Json ? field(o, 'label') : o.toString();
                  final help = o is Json ? field(o, 'description') : '';
                  final selected = picks.contains(label);
                  return ListTile(
                    selected: selected,
                    title: Text(label),
                    subtitle: help.isEmpty ? null : Text(help),
                    trailing: Icon(
                      selected ? Icons.check_circle : Icons.circle_outlined,
                      color: selected ? mint : pale,
                    ),
                    onTap: () => setState(() {
                      if (!picks.remove(label)) {
                        if (limit == 1) picks.clear();
                        if (picks.length < limit) picks.add(label);
                      }
                      problem = null;
                    }),
                  );
                },
              ),
          ]),
        if (q['free_text'] != false) ...[
          const SizedBox(height: 14),
          TextField(
            autocorrect: false,
            minLines: 1,
            maxLines: 6,
            decoration: InputDecoration(
              hintText: options.isEmpty
                  ? 'Your answer'
                  : 'Or write your own answer',
              helperText:
                  (text[key] ?? '').trim().isNotEmpty && picks.isNotEmpty
                  ? 'Your written answer replaces the selection.'
                  : null,
            ),
            onChanged: (v) => setState(() => text[key] = v),
          ),
        ],
        const SizedBox(height: 24),
      ],
    );
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: const Text('Answer agent')),
    body: SafeArea(
      child: ListView(
        padding: const EdgeInsets.all(20),
        children: [
          for (final q in widget.item.questions) form(q),
          if (problem != null)
            Padding(
              padding: const EdgeInsets.only(bottom: 12),
              child: Text(problem!, style: const TextStyle(color: gold)),
            ),
          FilledButton(
            onPressed: () => answer(false),
            child: const Text('Send answer'),
          ),
          TextButton(onPressed: () => answer(true), child: const Text('Skip')),
          TextButton(
            onPressed: () =>
                showTool(context, widget.remote, 'activity', 'Activity'),
            child: const Text('View previews and follow-ups'),
          ),
        ],
      ),
    ),
  );
}
