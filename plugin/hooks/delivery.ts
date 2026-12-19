import type { EngineInterface, Register } from 'claude-code'

// Kitchen's supervisor writes each ticket or report for this session to its mailbox as
// <key>.json. The mod claims one by renaming it to <key>.claimed, which only one caller can do,
// so a reload, restart or overlapping timer never submits it twice, and one the supervisor
// withdrew first is never claimed. The claim is touched to record when it was taken. Once the
// submit settles it writes <key>.accepted (the prompt's turn has started) or <key>.refused.
// The mailbox waits SUBMIT_TIMEOUT_MS for a submit, then moves on while that submit goes on and
// records its own outcome when it settles.
// After a Stop (Esc, Ctrl+C) Claude drops every plugin prompt until a person sends input, so
// the mod claims nothing while <box>/stopped exists; a person's prompt removes it.
// While one of Claude's dialogs holds the session (an account choice, the usage-limit menu),
// the mod leaves <box>/dialog, holding when it opened, and claims nothing until it closes. The
// marker's writes run one after another, so the file ends as the last state left it.
const SUBMIT_TIMEOUT_MS = 60_000

// Writes the dialog marker when `open`, else removes it if present; a failure is shown, not thrown.
async function markDialog($: EngineInterface, box: string, open: boolean) {
  try {
    if (open) await $.fs.write(`${box}/dialog`, String(await $.clock.now()))
    else if (await $.fs.exists(`${box}/dialog`)) await $.fs.remove(`${box}/dialog`)
  } catch (error) {
    $.ui.toast(`Kitchen could not mark the dialog in its mailbox (${String(error)})`)
  }
}

export const register: Register = on => {
  let box = ''
  let stopped = false
  let dialog = false
  let marking = Promise.resolve()
  on('session.state', async ($, e, next) => {
    const open = e.status === 'waiting' && e.waitingFor === 'dialog open'
    if (box && open !== dialog) {
      dialog = open
      await (marking = marking.then(() => markDialog($, box, open)))
    }
    return next(e)
  })
  on('session.stop', async ($, e, next) => {
    if (box) {
      stopped = true
      await $.fs.write(`${box}/stopped`, String(await $.clock.now()))
    }
    return next(e)
  })
  on('prompt.submit', async ($, e, next) => {
    const result = await next(e)
    if (stopped && !('drop' in result) && ['composer', 'bridge'].includes(e.origin.kind)) {
      stopped = false
      await $.fs.remove(`${box}/stopped`)
    }
    return result
  })
  on('session.start', async ($, e, next) => {
    const result = await next(e)
    const home = await $.env.get('KITCHEN_INSTANCE')
    const execution = await $.env.get('KITCHEN_EXECUTION')
    if (!home || !execution) return result
    box = `${home}/agents/${execution}/mailbox`
    // A marker left by an earlier load would hold the queue until a state change no one sends.
    // A reload during an open dialog drops the hold until Claude's next state change; the
    // delivery's submit still waits for the session to be idle. Cleared before any await, so a
    // dialog that opens from here on is marked after it.
    dialog = false
    const cleared = (marking = marking.then(() => markDialog($, box, false)))
    stopped = await $.fs.exists(`${box}/stopped`)
    await cleared
    const { version } = await $.session.version()
    await $.fs.write(`${box}/ready`, version)
    const deliver = async (key: string) => {
      let outcome = 'accepted'
      let detail = ''
      try {
        const delivery = JSON.parse(await $.fs.read(`${box}/${key}.claimed`))
        if (delivery.execution !== execution) {
          ;[outcome, detail] = ['refused', 'the delivery names another session']
        } else {
          const submitted = await $.prompt.submit({ text: delivery.text, asUser: true })
          if ('drop' in submitted) [outcome, detail] = ['refused', `a prompt hook dropped it: ${submitted.drop}`]
        }
      } catch (error) {
        ;[outcome, detail] = ['refused', String(error)]
      }
      // The supervisor settles a claim left without an outcome, so a failed write is shown here.
      try {
        await $.fs.write(`${box}/${key}.${outcome}`, detail)
      } catch (error) {
        $.ui.toast(`Kitchen could not record the delivery result (${key}: ${String(error)})`)
      }
    }
    let running = false
    $.clock.every(1000, async () => {
      if (running || stopped || dialog) return
      running = true
      try {
        const names = new Set((await $.fs.list(box)).map(f => f.name))
        for (const name of [...names].sort()) {
          const key = name.slice(0, -'.json'.length)
          if (stopped || dialog) break
          if (!name.endsWith('.json') || names.has(`${key}.claimed`)) continue
          const claim = await $.process.run(['/bin/mv', `${box}/${name}`, `${box}/${key}.claimed`])
          if (claim.exitCode !== 0) continue
          await $.process.run(['/usr/bin/touch', `${box}/${key}.claimed`])
          await Promise.race([deliver(key), $.clock.sleep(SUBMIT_TIMEOUT_MS)])
        }
      } finally {
        running = false
      }
    })
    return result
  })
}
