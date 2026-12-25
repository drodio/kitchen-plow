import { expect, test } from 'claude-code/testing'

// The text src/supervisor/tests.rs pins as the supervisor's report layout; change both together.
const NOTICE =
  'From: kitchen-supervisor\nCook eng · ticket untracked · ctx=unknown\nReport 9f8e (blocked)\n\n' +
  'No startup check-in within 30 seconds.\nLook at its screen with kitchen peek eng.\n' +
  'Acknowledge with: kitchen reports --ack 9f8e'
const REPORT =
  'From: kitchen-supervisor\nCook eng-2 · ticket 1a2b3c4d · ctx=3%\nReport 7c6d (completed)\n' +
  '  Done: parser fixed.  \nSecond line.\nAcknowledge with: kitchen reports --ack 7c6d'
// How Claude Code draws a long prompt while it waits behind a running turn: cut short, then a marker.
const CUT = '\n[truncated for display]'
const TRUNCATED = REPORT.slice(0, REPORT.indexOf('\nSecond line.')) + CUT
// Tickets as src/claude.rs delivers them, each with the row it draws.
const ANSWER = 'This is not a new work ticket; do not answer it.'
const INFO = 'Notice: information only. This is not a new work ticket; do not answer it.'
const reply = (kitchen: string, id: string) =>
  `Reply when ready: kitchen ticket sous --kitchen-id ${kitchen} --reply-to ${id} "your answer"`
const TICKETS = [
  // To a cook: no route line, so even a line shaped like one is the body.
  ['Kitchen ticket 5e6f1a2b\nFrom: sous\n\n Do the thing. \nThen more.', 'kitchen · sous · Do the thing.'],
  ['Kitchen ticket 5e6f1a2b\nFrom: outside\nFix it.', 'kitchen · outside · Fix it.'],
  [`Kitchen ticket 5e6f1a2b\nFrom: eng\nAnswer to your ticket 1a2b3c4d. ${ANSWER}`, `kitchen · eng · Answer to your ticket 1a2b3c4d. ${ANSWER}`],
  // A route line is always followed by a newline, so a whole body shaped like one is the body.
  [`Kitchen ticket 5e6f1a2b\nFrom: web/sous\nAnswer to your ticket the one from noon. ${ANSWER}`, `kitchen · web/sous · Answer to your ticket the one from noon. ${ANSWER}`],
  // To a sous from outside any kitchen (no route line; the sous role says how to answer one).
  ['Kitchen ticket c6f69faa\nFrom: outside\n', 'kitchen · outside · '],
  [`Kitchen ticket 5e6f1a2b\nFrom: web/sous\n${reply("'9f8e7d6c'", '1a2b3c4d')}`, `kitchen · web/sous · ${reply("'9f8e7d6c'", '1a2b3c4d')}`],
  [
    `Kitchen ticket c6f69faa\nFrom: outside\n[A12] About Q24: change it on preview?\nMore.`,
    'kitchen · outside · [A12] About Q24: change it on preview?',
  ],
  [
    `Kitchen ticket c6f69faa\nFrom: outside\nShip it?\nReply with: reply-tool 12 "your answer"`,
    'kitchen · outside · Ship it?',
  ],
  // To a sous from a peer kitchen's sous, whose folder names may hold spaces and quotes.
  [`Kitchen ticket 1a2b3c4d\nFrom: plain folder/sous\n${reply("'9f8e7d6c'", '1a2b3c4d')}\nCheck it.`, 'kitchen · plain folder/sous · Check it.'],
  [`Kitchen ticket 1a2b3c4d\nFrom:  odd/sous\n${reply("'my kitchen'", '1a2b3c4d')}\nCheck it.`, 'kitchen ·  odd/sous · Check it.'],
  [`Kitchen ticket 1a2b3c4d\nFrom: it's/sous\n${reply("'it'\\''s'", '1a2b3c4d')}\nCheck it.`, "kitchen · it's/sous · Check it."],
  [`Kitchen ticket 2b3c4d5e\nFrom: web/sous\nAnswer to your ticket 1a2b3c4d. ${ANSWER}\nIt builds.`, 'kitchen · web/sous · It builds.'],
  // A notice, from a peer kitchen's sous or from outside: its route line is not the row.
  [`Kitchen ticket 2b3c4d5e\nFrom: web/sous\n${INFO}\nRelease 17 is out.`, 'kitchen · web/sous · Release 17 is out.'],
  [`Kitchen ticket 2b3c4d5e\nFrom: outside\n${INFO}\nRelease 17 is out.`, 'kitchen · outside · Release 17 is out.'],
  // A cook gets no notices, so the line is its body.
  [`Kitchen ticket 2b3c4d5e\nFrom: web/eng\n${INFO}\nRelease 17 is out.`, `kitchen · web/eng · ${INFO}`],
  [`Kitchen ticket 2b3c4d5e\nFrom: web/sous\nAnswer to your ticket the one from noon. ${ANSWER}\nOk.`, 'kitchen · web/sous · Ok.'],
  // A schedule's run, to a sous or a cook: its first line names the schedule the row shows.
  ['Kitchen ticket 3c4d5e6f\nFrom: schedule:stand-up.2\nScheduled run: stand-up.2\nPlan the day.\nMore.', 'kitchen · schedule:stand-up.2 · Plan the day.'],
  // A run line naming another schedule, or a run whose text is that line alone, is the body.
  ['Kitchen ticket 3c4d5e6f\nFrom: schedule:a\nScheduled run: b\nPlan.', 'kitchen · schedule:a · Scheduled run: b'],
  ['Kitchen ticket 3c4d5e6f\nFrom: schedule:a\nScheduled run: a', 'kitchen · schedule:a · Scheduled run: a'],
  // Only a schedule's own ticket has a run line; from anyone else it is the text.
  ['Kitchen ticket 3c4d5e6f\nFrom: sous\nScheduled run: undefined\nPlan.', 'kitchen · sous · Scheduled run: undefined'],
  // Sent again: the note for the agent is not the row, before a schedule's run line too.
  ['Kitchen ticket 5e6f1a2b\nFrom: sous\nSent again (attempt 2): an earlier attempt may have run in full or in part. Check what was already done before repeating any of it.\nFix it.', 'kitchen · sous · Fix it.'],
  ['Kitchen ticket 3c4d5e6f\nFrom: schedule:a\nSent again (attempt 3): an earlier attempt may have run in full or in part. It was first sent on 2026-12-23 05:26 UTC. Check what was already done before repeating any of it.\nScheduled run: a\nPlan.', 'kitchen · schedule:a · Plan.'],
  // A note with nothing after it, or one that isn't kitchen's, is the body.
  ['Kitchen ticket 5e6f1a2b\nFrom: sous\nSent again (attempt 2): see above.\nFix it.', 'kitchen · sous · Sent again (attempt 2): see above.'],
  // A schedule's pause notice to the sous.
  [`Kitchen ticket 4d5e6f7a\nFrom: schedule:a\n${INFO}\nschedule a can't fire: eng no longer exists; paused.`, "kitchen · schedule:a · schedule a can't fire: eng no longer exists; paused."],
] as const
const row = (text: string, isExpanded = false, name = 'kitchen') => ({
  plugin: 'kitchen-view',
  component: 'UserMessage',
  props: { text, isExpanded, origin: { kind: 'plugin', name, asUser: true } as const },
})

for (const surface of ['terminal', 'desktop'] as const) {
  // Claude Code draws a submitted prompt's row before any prompt.submit hook runs, so the row
  // comes from the text alone, with nothing to look up.
  test(`${surface}: a ticket row is one line from its first drawing`, async $ => {
    for (const [text, line] of TICKETS) {
      const shown = await $.ui.mount({ ...row(text), surface })
      expect(await shown.find({ type: 'Text' })).toEqual(expect.objectContaining({ text: line }))
      await shown.unmount()
    }
  })
  test(`${surface}: a report row is one line from its first drawing`, async $ => {
    for (const [text, line] of [
      [NOTICE, 'kitchen · eng · No startup check-in within 30 seconds.'],
      [REPORT, 'kitchen · eng-2 · Done: parser fixed.'],
      [TRUNCATED, 'kitchen · eng-2 · Done: parser fixed.'],
    ]) {
      const shown = await $.ui.mount({ ...row(text), surface })
      expect(await shown.find({ type: 'Text' })).toEqual(expect.objectContaining({ text: line }))
      await shown.unmount()
    }
  })
  test(`${surface}: ctrl+o, malformed envelopes and other plugins' prompts keep Claude's row`, async $ => {
    const kept = [
      row(REPORT, true),
      row(REPORT, false, 'other'),
      row(TICKETS[0][0], true),
      row(TICKETS[0][0], false, 'other'),
      { ...row(TICKETS[0][0]), props: { ...row(TICKETS[0][0]).props, origin: { kind: 'composer' } as const } },
      ...[
        'Kitchen ticket 5e6f1a2b\nFrom: sous',
        'Kitchen ticket \nFrom: sous\nDo the thing.',
        'Kitchen ticket INVALID\nFrom: sous\nDo the thing.',
        'Kitchen ticket 5E6F1A2B\nFrom: sous\nDo the thing.',
        'Kitchen ticket 5e6f1a2\nFrom: sous\nDo the thing.',
        'Kitchen ticket 5e6f1a2b\nFrom: \nDo the thing.',
        'Kitchen ticket 5e6f1a2b\nFrom:  sous\nDo the thing.',
        'Kitchen ticket 5e6f1a2b\nFrom: web/\nDo the thing.',
        'Kitchen ticket 5e6f1a2b\nFrom: a/b/sous\nDo the thing.',
        'Kitchen ticket 5e6f1a2b\nDo the thing.\nMore.',
        'Ticket 5e6f1a2b\nFrom: sous\nDo the thing.',
      ].map(text => row(text)),
      row(REPORT.replace('From: kitchen-supervisor', 'From: sous')),
      row(REPORT.slice(0, REPORT.lastIndexOf('\nAcknowledge'))),
      row(TRUNCATED.replace('From: kitchen-supervisor', 'From: sous')),
      row(`Plain text${CUT}`),
      // A kitchen row whose envelope is malformed anywhere stays in full, so the fault shows.
      ...[
        ['--ack 7c6d', '--ack '],
        ['--ack 7c6d', '--ack 7c6e'],
        [' · ctx=3%', ' · ctx='],
        [' (completed)', ' ()'],
        [' (completed)', ' ( )'],
        [' (completed)', ' (\t)'],
        [' · ctx=3%', ' · ctx= '],
        [' · ctx=3%', ' · ctx=\t'],
        ['Cook eng-2', 'Cook  '],
        ['Cook eng-2', 'Cook \t'],
        [' · ticket 1a2b3c4d', ' · ticket  '],
        ['Report 7c6d', 'Report \t'],
        ['Report 7c6d', 'Report '],
        [' · ticket 1a2b3c4d', ' · ticket '],
        ['Cook eng-2', 'Cook '],
      ].map(([from, to]) => row(REPORT.replace(from!, to!))),
    ]
    for (const props of kept) {
      const native = await $.ui.mount({ ...props, surface })
      expect(await native.find({ text: /^kitchen · / })).toBeUndefined()
      await native.unmount()
    }
  })
}
