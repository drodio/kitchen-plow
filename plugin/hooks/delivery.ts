import type { Register } from 'claude-code'

// Kitchen's supervisor writes each ticket or report for this session to its mailbox as
// <key>.json. The mod claims one by renaming it to <key>.claimed, which only one caller can do,
// so a reload, restart or overlapping timer never submits it twice, and one the supervisor
// withdrew first is never claimed. The claim is touched to record when it was taken. Once the
// submit settles it writes <key>.accepted (the prompt's turn has started), <key>.not_submitted (it
// never reached Claude, or a prompt hook dropped it) or <key>.unknown (the submit gave an error,
// which can come after Claude took the prompt). Only not_submitted lets kitchen send it again.
// The mailbox waits SUBMIT_TIMEOUT_MS for a submit, then moves on while that submit goes on and
// records its own outcome when it settles.
// After a Stop (Esc, Ctrl+C) Claude drops every plugin prompt until a person sends input, so
// the mod claims nothing, and <box>/stopped holds when that was. It also claims nothing while one of
// Claude's dialogs holds the session (an account choice, the usage-limit menu), and <box>/dialog
// holds when it opened. Once a second each file is made to match what Claude last said, so a call
// that failed, hung or landed late is put right.
// Every RECORD_EVERY seconds <box>/tick says what the claiming timer is doing, for kitchen's report
// of a ticket nobody took: an old record means the timer (or its writes) stopped, a fresh one names
// the step a check is held at, or why the last check failed. It opens with the time it was taken,
// since a write given up on can still land, over a newer record: the file's own time would then make
// it look fresh.
const RECORD_EVERY = 10
const SUBMIT_TIMEOUT_MS = 60_000
// Each listing, claim, touch and marker call gets STEP_TIMEOUT_MS. A call that never answers (seen
// on a Mac under very heavy load) would otherwise hold the tick, and with it every later claim, for good.
// The tick gives up on it, and the next tick starts afresh. A claim that gave no answer may still
// land, so its delivery is recorded as not submitted and not tried again under that key; a touch
// that gave none only loses the claim's time.
const STEP_TIMEOUT_MS = 20_000
/** A step that gave no answer in STEP_TIMEOUT_MS; it may still finish. */
class NoAnswer extends Error {}

export const register: Register = on => {
  let box = ''
  let stopped = false
  // Which dialog is open, counted from 1, or 0 for none.
  let dialog = 0
  let dialogs = 0
  let polling = false
  on('session.state', (_, e, next) => {
    // Heard again while it is still open, it is the same dialog.
    dialog = e.status === 'waiting' && e.waitingFor === 'dialog open' ? dialog || ++dialogs : 0
    return next(e)
  })
  on('session.stop', (_, e, next) => {
    if (box) stopped = true
    return next(e)
  })
  on('prompt.submit', async ($, e, next) => {
    const result = await next(e)
    if (stopped && !('drop' in result) && ['composer', 'bridge'].includes(e.origin.kind)) {
      stopped = false
    }
    return result
  })
  on('session.start', async ($, e, next) => {
    const result = await next(e)
    const home = await $.env.get('KITCHEN_INSTANCE')
    const execution = await $.env.get('KITCHEN_EXECUTION')
    if (!home || !execution) return result
    box = `${home}/agents/${execution}/mailbox`
    // Read once a load: after that the file trails `stopped` by up to a second.
    if (!polling && (await $.fs.exists(`${box}/stopped`))) stopped = true
    // A program starts in the session's folder unless told otherwise, and can't once an agent deleted
    // that folder. The mailbox is there for as long as the session is.
    const run = (argv: string[]) => $.process.run(argv, { cwd: box })
    const { version } = await $.session.version()
    await $.fs.write(`${box}/ready`, version)
    const deliver = async (key: string, at: (step: string) => void) => {
      let outcome = 'accepted'
      let detail = ''
      let submitting = false
      at(`reading ${key}`)
      try {
        const delivery = JSON.parse(await $.fs.read(`${box}/${key}.claimed`))
        if (delivery.execution !== execution) {
          ;[outcome, detail] = ['not_submitted', 'the delivery names another session']
        } else {
          at(`submitting ${key}`)
          submitting = true
          const submitted = await $.prompt.submit({ text: delivery.text, asUser: true })
          if ('drop' in submitted) [outcome, detail] = ['not_submitted', `a prompt hook dropped it: ${submitted.drop}`]
        }
      } catch (error) {
        ;[outcome, detail] = [submitting ? 'unknown' : 'not_submitted', String(error)]
      }
      // The supervisor settles a claim left without an outcome, so a failed write is shown here.
      at(`recording the outcome of ${key}`)
      try {
        await $.fs.write(`${box}/${key}.${outcome}`, detail)
      } catch (error) {
        $.ui.toast(`Kitchen could not record the delivery result (${key}: ${String(error)})`)
      }
    }
    const within = <T>(step: string, work: Promise<T>) =>
      Promise.race([
        work,
        $.clock.sleep(STEP_TIMEOUT_MS).then((): never => {
          throw new NoAnswer(`kitchen delivery: ${step} gave no answer in ${STEP_TIMEOUT_MS / 1000} s`)
        }),
      ])
    // One set of timers a load, however often this event comes: two would share the marker's files.
    if (polling) return result
    polling = true
    // Keeps a hold's marker file matching the one that is open: its number, or 0 for none.
    // Each has its own timer: a claim's submit can hold the claiming one for a minute, and may be what
    // opened the dialog.
    const mark = (name: string, hold: string, open: () => number) => {
      const file = `${box}/${name}`
      let marking = false
      let opened = ''
      let seen = 0
      // The one the file is for; 0 until this load has seen to it.
      let filed = 0
      let unmarked = ''
      $.clock.every(1000, async () => {
        if (marking) return
        marking = true
        try {
          // Kept while the hold is open: a marker put back is the same one, reported once.
          // The next one can open before a look finds the last closed.
          const now = open()
          if (now !== seen) opened = ''
          seen = now
          if (now && !opened) opened = String(await within('reading the clock', Promise.resolve($.clock.now())))
          const marked = await within(`looking for a ${hold} marker`, $.fs.exists(file))
          const current = now && open() === now
          // A marker from an earlier load is kept: its dialog may be this one.
          if (current && (!marked || (filed && filed !== now))) {
            // Written aside, then moved into place: a write isn't atomic, and kitchen polls the file.
            await within(`marking a ${hold}`, $.fs.write(`${file}.new`, opened))
            const placed = await within(`placing a ${hold} marker`, run(['/bin/mv', `${file}.new`, file]))
            if (placed.exitCode !== 0) throw new Error(`kitchen delivery: placing a ${hold} marker failed: ${placed.stderr}`)
          } else if (!open() && marked) await within(`clearing a ${hold} marker`, $.fs.remove(file))
          if (current) filed = now
          unmarked = ''
        } catch (error) {
          if (String(error) !== unmarked) {
            unmarked = String(error)
            void Promise.resolve()
              .then(() => $.ui.toast(unmarked))
              .catch(() => {})
          }
        } finally {
          marking = false
        }
      })
    }
    mark('dialog', 'dialog', () => dialog)
    mark('stopped', 'Stop', () => Number(stopped))
    let running = false
    let shown = ''
    let step = ''
    let failed = ''
    let held = 0
    let fired = 0
    let recording = false
    const record = async () => {
      if (recording) return
      recording = true
      // Never awaited by the timer, and a failure is left to show as an old record.
      try {
        const taken = await within('reading the clock', Promise.resolve($.clock.now()))
        // A check that began this second is an ordinary one, not held up.
        const doing =
          running && held > 0
            ? `a check has run for about ${held} s, at: ${step}`
            : stopped || dialog
              ? 'holding tickets for a Stop or a dialog'
              : failed
                ? `the last check failed at: ${failed}`
                : 'no check is held up'
        await within('recording the last check', $.fs.write(`${box}/tick`, `${taken} ${doing}`))
      } catch {}
      recording = false
    }
    $.clock.every(1000, async () => {
      held = running ? held + 1 : 0
      if (++fired % RECORD_EVERY === 0) void record()
      if (running || stopped || dialog) return
      running = true
      let failure = ''
      try {
        step = 'listing the mailbox'
        const names = new Set((await within('listing the mailbox', $.fs.list(box))).map(f => f.name))
        for (const name of [...names].sort()) {
          const key = name.slice(0, -'.json'.length)
          if (stopped || dialog) break
          if (!name.endsWith('.json') || names.has(`${key}.claimed`) || names.has(`${key}.not_submitted`)) continue
          step = `claiming ${key}`
          const claim = await within('claiming a delivery', run(['/bin/mv', `${box}/${name}`, `${box}/${key}.claimed`])).catch(
            async (error: unknown) => {
              // A claim that failed outright didn't land, so the next tick tries it again.
              if (error instanceof NoAnswer) {
                step = `recording the refusal of ${key}`
                await within('recording a refusal', $.fs.write(`${box}/${key}.not_submitted`, `${error.message}; it was not submitted`)).catch(() => {})
              }
              throw error
            },
          )
          if (claim.exitCode !== 0) {
            failure = `${step}: ${claim.stderr}`
            continue
          }
          step = `marking the claim of ${key}`
          await within('marking a claim', run(['/usr/bin/touch', `${box}/${key}.claimed`])).catch(() => {})
          // A delivery no longer waited for must not rename a later check's step.
          let waiting = true
          await Promise.race([deliver(key, doing => waiting && (step = doing)), $.clock.sleep(SUBMIT_TIMEOUT_MS)])
          waiting = false
        }
        shown = ''
      } catch (error) {
        failure = `${step}: ${String(error)}`
        // Shown once per problem, not once a second while it lasts; the next tick tries again.
        if (String(error) !== shown) {
          shown = String(error)
          // Not awaited: a toast that never settles mustn't hold the tick.
          void Promise.resolve()
            .then(() => $.ui.toast(shown))
            .catch(() => {})
        }
      } finally {
        // One line of the report.
        failed = failure.replace(/\s+/g, ' ').trim()
        running = false
      }
    })
    return result
  })
}
