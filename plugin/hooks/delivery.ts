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
// Each listing, claim, touch and dialog marker gets STEP_TIMEOUT_MS. A call that never answers (seen on a Mac
// under very heavy load) would otherwise hold the tick, and with it every later claim, for good.
// The tick gives up on it, and the next tick starts afresh. A claim that gave no answer may still
// land, so its delivery is recorded as refused (never submitted) and not tried again; a touch
// that gave none only loses the claim's time.
const STEP_TIMEOUT_MS = 20_000
/** A step that gave no answer in STEP_TIMEOUT_MS; it may still finish. */
class NoAnswer extends Error {}

const within = <T>($: EngineInterface, step: string, work: Promise<T>) =>
  Promise.race([
    work,
    $.clock.sleep(STEP_TIMEOUT_MS).then((): never => {
      throw new NoAnswer(`kitchen delivery: ${step} gave no answer in ${STEP_TIMEOUT_MS / 1000} s`)
    }),
  ])

// Writes the dialog marker when `open`, else removes it if present; a failure is shown, not thrown.
async function markDialog($: EngineInterface, box: string, open: boolean) {
  const mark = async () => {
    if (open) await $.fs.write(`${box}/dialog`, String(await $.clock.now()))
    else if (await $.fs.exists(`${box}/dialog`)) await $.fs.remove(`${box}/dialog`)
  }
  try {
    await within($, 'marking a dialog', mark())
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
    // A dialog still open keeps its marker, so it is reported once; any other state clears one, also
    // one whose removal failed before.
    const same = open && dialog
    dialog = open
    if (box && !same) await (marking = marking.then(() => markDialog($, box, open)))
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
    // An earlier load may have left a marker for a dialog that has closed since. Claude raises a
    // state other than idle again for a mod that reloads, perhaps before this, so the marker is
    // set to what this load has heard. Queued before any await, so later changes come after it.
    const open = dialog
    const marked = (marking = marking.then(() => markDialog($, box, open)))
    stopped = await $.fs.exists(`${box}/stopped`)
    await marked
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
    let shown = ''
    $.clock.every(1000, async () => {
      if (running || stopped || dialog) return
      running = true
      try {
        const names = new Set((await within($, 'listing the mailbox', $.fs.list(box))).map(f => f.name))
        for (const name of [...names].sort()) {
          const key = name.slice(0, -'.json'.length)
          if (stopped || dialog) break
          if (!name.endsWith('.json') || names.has(`${key}.claimed`) || names.has(`${key}.refused`)) continue
          const claim = await within($, 'claiming a delivery', $.process.run(['/bin/mv', `${box}/${name}`, `${box}/${key}.claimed`])).catch(
            async (error: unknown) => {
              // A claim that failed outright didn't land, so the next tick tries it again.
              if (error instanceof NoAnswer) {
                await within($, 'recording a refusal', $.fs.write(`${box}/${key}.refused`, `${error.message}; it was not submitted`)).catch(() => {})
              }
              throw error
            },
          )
          if (claim.exitCode !== 0) continue
          await within($, 'marking a claim', $.process.run(['/usr/bin/touch', `${box}/${key}.claimed`])).catch(() => {})
          await Promise.race([deliver(key), $.clock.sleep(SUBMIT_TIMEOUT_MS)])
        }
        shown = ''
      } catch (error) {
        // Shown once per problem, not once a second while it lasts; the next tick tries again.
        if (String(error) !== shown) {
          shown = String(error)
          // Not awaited: a toast that never settles mustn't hold the tick.
          void Promise.resolve()
            .then(() => $.ui.toast(shown))
            .catch(() => {})
        }
      } finally {
        running = false
      }
    })
    return result
  })
}
