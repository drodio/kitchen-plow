import type { Register } from 'claude-code'

// Draws a ticket or report the kitchen plugin submitted as one line:
// `kitchen · <sender or cook> · <first line of its body>`. The kitchen plugin can't draw its own
// prompts' rows (a plugin's hooks never run on what it submitted), so this separate plugin does.
// The row is read from the prompt's own text, so its first drawing is already one line. ctrl+o,
// or any other prompt, keeps Claude's own row; the model reads the full text either way.
export const register: Register = on => {
  on('ui.render', { component: 'UserMessage' }, ($, e, next) => {
    const { origin, isExpanded, text } = e.props
    const summary =
      origin.kind === 'plugin' && origin.name === 'kitchen' && !isExpanded && (report(text) ?? ticket(text))
    if (!summary) return next(e)
    const { Text } = $.ui.resolve(e)
    return <Text wrap="truncate-end">{summary}</Text>
  })
}

const row = (who: string, body: string[]) =>
  `kitchen · ${who} · ${(body.find(l => l.trim() !== '') ?? '').trim()}`

// A report as the supervisor writes it (src/supervisor.rs):
//   From: kitchen-supervisor
//   Cook <name> · ticket <id> · ctx=<n>
//   Report <id> (<outcome>)
//   <the cook's answer, or a notice's reason>
//   Acknowledge with: kitchen reports --ack <id>
// Only that whole envelope collapses: any other text, or a malformed one, keeps Claude's row.
function report(text: string): string | undefined {
  const lines = text.split('\n')
  const last = lines.length - 1
  const cook = /^Cook (\S+) · ticket \S+ · ctx=\S+$/.exec(lines[1] ?? '')?.[1]
  const id = /^Report (\S+) \([^()\s]+\)$/.exec(lines[2] ?? '')?.[1]
  if (
    lines[0] !== 'From: kitchen-supervisor' ||
    !cook ||
    !id ||
    last < 3 ||
    lines[last] !== `Acknowledge with: kitchen reports --ack ${id}` &&
    // Claude Code cuts a long prompt waiting behind a running turn and ends it with this marker.
    lines[last] !== '[truncated for display]'
  ) {
    return undefined
  }
  return row(cook, lines.slice(3, last))
}

// A sender is an agent (`outside` included), `<kitchen>/<agent>`, or `schedule:<name>`; a kitchen
// is named after its folder (src/project.rs), so it may hold spaces anywhere but no `/`.
const SENDER = /^From: ((?:[^/]+\/)?[A-Za-z0-9_-]+|schedule:[A-Za-z0-9._-]+)$/
// The answer names the peer's ticket as its sous typed it; platform::quote wraps the kitchen id.
const ANSWER = /^Answer to your ticket .+\. This is not a new work ticket; do not answer it\.$/
const REPLY = /^Reply when ready: kitchen ticket sous --kitchen-id '(?:[^']|'\\'')*' --reply-to (\S+) "your answer"$/
// A notice's route line (NOTICE in src/claude.rs), to a sous from a peer kitchen's sous or outside.
const NOTICE = 'Notice: information only. This is not a new work ticket; do not answer it.'

// What an agent is told ahead of a ticket sent again (Ticket::sent_again_note in src/attempt.rs).
const AGAIN =
  /^Sent again \(attempt \d+\): an earlier attempt may have run in full or in part\..* Check what was already done before repeating any of it\.$/

// A ticket as kitchen delivers it (Claude::deliver in src/claude.rs):
//   Kitchen ticket <id>        (eight hex digits, src/state.rs short_id)
//   From: <sender>
//   [a route line, only to a sous: NOTICE for a notice from a peer kitchen's sous, outside or a
//    schedule; otherwise from a peer kitchen's sous, ANSWER when the ticket answers one, else
//    REPLY naming this ticket's own id]
//   [AGAIN, for one that an earlier attempt may have run]
//   [from a schedule that isn't sending a notice, `Scheduled run: <name>` (Supervisor::fire_schedules
//    in src/supervisor.rs), to any agent; the row already names the schedule]
//   <the ticket's text>
// A cook's ticket has no route line, so a body from a sous that starts with exactly ANSWER, or
// one from a sous or outside that starts with exactly NOTICE, reads as one; nothing in the text
// tells those apart.
function ticket(text: string): string | undefined {
  const lines = text.split('\n')
  const id = /^Kitchen ticket ([0-9a-f]{8})$/.exec(lines[0] ?? '')?.[1]
  const sender = SENDER.exec(lines[1] ?? '')?.[1]
  if (!id || !sender || lines.length < 3) return undefined
  const route = lines[2]!
  const peer = sender === 'sous' || sender.endsWith('/sous')
  const schedule = /^schedule:(.+)$/.exec(sender)?.[1]
  // Kitchen ends a route line with a newline even before an empty text, so a last line is body.
  const routed =
    ((peer || sender === 'outside' || schedule) && route === NOTICE) ||
    (peer && (ANSWER.test(route) || REPLY.exec(route)?.[1] === id))
  const body = lines.slice(2)
  if (routed && body.length > 1) body.shift()
  if (AGAIN.test(body[0]!) && body.length > 1) body.shift()
  if (schedule && body[0] === `Scheduled run: ${schedule}` && body.length > 1) body.shift()
  return row(sender, body)
}
