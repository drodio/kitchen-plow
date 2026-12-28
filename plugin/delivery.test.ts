import { expect, mock, test } from 'claude-code/testing'

const BOX = '/k/agents/x/mailbox'

// A mailbox in memory beneath the mod: file name to contents. `listed` runs after each listing. `run`
// may give the error a program ends with.
function mailbox(
  on: Parameters<Parameters<typeof test>[1]>[1],
  files: Record<string, string>,
  listed = (_: Map<string, string>) => {},
  list?: (box: Map<string, string>) => Promise<void> | void,
  run?: (argv: string[], cwd?: string) => Promise<string | void> | string | void,
  remove?: () => Promise<void> | void,
  write?: (name: string, box: Map<string, string>) => Promise<void> | void,
  exists?: (name: string) => void,
) {
  const box = new Map(Object.entries(files))
  mock.env(on, { KITCHEN_INSTANCE: '/k', KITCHEN_EXECUTION: 'x' })
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  on('session.version', () => ({ value: { version: 'test' } }))
  on('fs.list', async () => {
    await list?.(box)
    const value = [...box.keys()].map(name => ({ name, kind: 'file' as const, size: 0, mtimeMs: 0 }))
    listed(box)
    return { value }
  })
  on('fs.read', (_, e) => ({ value: box.get(e.path.slice(BOX.length + 1)) ?? '' }))
  on('fs.write', async (_, e) => {
    const name = e.path.slice(BOX.length + 1)
    await write?.(name, box)
    box.set(name, e.text)
    return { value: undefined }
  })
  on('fs.exists', (_, e) => {
    const name = e.path.slice(BOX.length + 1)
    exists?.(name)
    return { value: box.has(name) }
  })
  on('fs.remove', async (_, e) => (await remove?.(), box.delete(e.path.slice(BOX.length + 1)), { value: undefined }))
  on('process.run', async (_, e) => {
    const stderr = await run?.(e.argv, e.init?.cwd)
    if (stderr) return { value: { exitCode: 1, stdout: '', stderr } }
    const [command, ...paths] = e.argv
    const [from, to] = paths.map(path => path.slice(BOX.length + 1))
    const ok = { value: { exitCode: 0, stdout: '', stderr: '' } }
    if (command === '/usr/bin/touch') return ok
    if (!box.has(from)) return { value: { exitCode: 1, stdout: '', stderr: 'No such file' } }
    box.set(to, box.get(from) ?? '')
    box.delete(from)
    return ok
  })
  return box
}
const delivery = (text: string) => JSON.stringify({ execution: 'x', text })
// The last check record without the time it opens with.
const doing = (box: Map<string, string>) => (box.get('tick') ?? '').replace(/^\d+ /, '')

test('a submit held past the timeout lets the mailbox go on and still records its outcome', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('first'), 't2.json': delivery('second') })
  const submitted: string[] = []
  let settle = () => {}
  on('prompt.submit', (_, e) => {
    submitted.push(e.text)
    if (e.text !== 'first') return { text: e.text }
    return new Promise(resolve => (settle = () => resolve({ text: e.text })))
  })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(submitted).toEqual(['first'])
  await clock.advance(60_000)
  await clock.advance(1000)
  // The held submit is never settled; the next delivery goes ahead of it.
  expect(submitted).toEqual(['first', 'second'])
  expect(box.has('t2.accepted')).toBe(true)
  expect(box.has('t1.accepted') || box.has('t1.not_submitted') || box.has('t1.unknown')).toBe(false)
  settle()
  await clock.settle()
  expect(box.has('t1.accepted')).toBe(true)
  expect(box.has('t1.not_submitted')).toBe(false)
})

test('a delivery that names another session is refused without a submit', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': JSON.stringify({ execution: 'other', text: 'not yours' }) })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(submitted).toEqual([])
  expect(box.get('t1.not_submitted')).toBe('the delivery names another session')
  expect(box.has('t1.accepted')).toBe(false)
})

test('a submit that gives an error after Claude took the prompt is not called refused', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('taken') })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => {
    submitted.push(e.text)
    throw new Error('socket closed')
  })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  await clock.advance(1000)
  expect(submitted).toEqual(['taken'])
  expect(box.has('t1.unknown')).toBe(true)
  expect(box.has('t1.not_submitted') || box.has('t1.accepted')).toBe(false)
})

test('a delivery a prompt hook drops is refused with the hook reason', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('dropped') })
  on('prompt.submit', () => ({ drop: 'blocked by policy' }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(box.get('t1.not_submitted')).toBe('a prompt hook dropped it: blocked by policy')
  expect(box.has('t1.accepted')).toBe(false)
})

test('a delivery withdrawn after the mod listed it is never claimed or refused', async ($, on) => {
  const clock = mock.clock(on)
  // The supervisor withdraws the post between the mod's listing and its claim.
  const box = mailbox(on, { 't1.json': delivery('withdrawn') }, box => box.delete('t1.json'))
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(submitted).toEqual([])
  expect([...box.keys()]).toEqual(['ready'])
})

test('after a Stop the mod claims nothing until a person sends input', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('queued'), 't2.json': delivery('later') })
  const submitted: string[] = []
  // A Stop during the first delivery leaves the rest of the batch unclaimed.
  on('prompt.submit', (_, e) => (submitted.push(e.text), e.text === 'queued' && void $.session.stop({ isTurnRunning: true }), { text: e.text }))
  on('session.stop', (_, e) => ({ isTurnRunning: e.isTurnRunning }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.stop({ isTurnRunning: true })
  await clock.advance(1000)
  expect(submitted).toEqual([])
  expect(box.has('t1.json') && box.has('stopped')).toBe(true)
  // A background task's own turn is not a person's input.
  await $.prompt.submit({ text: 'task done', origin: { kind: 'task-notification' }, wait: true })
  await clock.advance(1000)
  expect(box.has('t1.json') && box.has('stopped')).toBe(true)
  await $.prompt.submit({ text: 'ok', origin: { kind: 'composer' }, wait: true })
  await clock.advance(1000)
  expect(submitted).toEqual(['task done', 'ok', 'queued'])
  expect(box.has('t1.accepted') && box.has('t2.json')).toBe(true)
})

test('a listing that never answers holds up the mailbox only until the tick gives up on it', async ($, on) => {
  const clock = mock.clock(on)
  let calls = 0
  const box = mailbox(on, { 't1.json': delivery('after the hang') }, undefined, () => {
    if (++calls === 1) return new Promise<void>(() => {})
  })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('ui.toast', () => ({ value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(19_000)
  // One listing at a time: the hung one holds the ticks until it is given up on.
  expect(calls).toBe(1)
  expect(submitted).toEqual([])
  await clock.advance(2000)
  expect(submitted).toEqual(['after the hang'])
  expect(box.has('t1.accepted')).toBe(true)
})

test('a tick that fails leaves the next tick to claim', async ($, on) => {
  const clock = mock.clock(on)
  let calls = 0
  const box = mailbox(on, { 't1.json': delivery('after the failure') }, undefined, () => {
    if (++calls === 1) throw new Error('EIO')
  })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('ui.toast', () => ({ value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  await clock.advance(1000)
  expect(submitted).toEqual(['after the failure'])
  expect(box.has('t1.accepted')).toBe(true)
})

test('a claim that never answers is refused, not lost, and the mailbox goes on', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('stuck'), 't2.json': delivery('next') }, undefined, undefined, argv => {
    if (argv[0] === '/bin/mv' && argv[1].endsWith('t1.json')) return new Promise<void>(() => {})
  })
  const submitted: string[] = []
  const toasts: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('ui.toast', (_, e) => (toasts.push(String(e.text ?? e)), { value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(21_000)
  expect(box.get('t1.not_submitted')).toContain('gave no answer')
  expect(toasts).toHaveLength(1)
  await clock.advance(2000)
  // Refused, so never tried again or submitted.
  expect(submitted).toEqual(['next'])
  expect(box.has('t1.json')).toBe(true)
  expect(box.has('t2.accepted')).toBe(true)
})

test('a touch that never answers still delivers', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('touched late') }, undefined, undefined, argv => {
    if (argv[0] === '/usr/bin/touch') return new Promise<void>(() => {})
  })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(21_000)
  expect(submitted).toEqual(['touched late'])
  expect(box.has('t1.accepted')).toBe(true)
})

test('a claim that fails outright is tried again on the next tick', async ($, on) => {
  const clock = mock.clock(on)
  let moves = 0
  const box = mailbox(on, { 't1.json': delivery('second try') }, undefined, undefined, argv => {
    if (argv[0] === '/bin/mv' && ++moves === 1) throw new Error('spawn failed')
  })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('ui.toast', () => ({ value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(box.has('t1.not_submitted')).toBe(false)
  await clock.advance(1000)
  expect(submitted).toEqual(['second try'])
  expect(box.has('t1.accepted')).toBe(true)
})

test('while a Claude dialog holds the session the mod claims nothing, and goes on once it closes', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('queued') })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  expect(submitted).toEqual([])
  expect(box.has('t1.json') && box.has('dialog')).toBe(true)
  // Heard again while it is still open, it keeps its marker, which kitchen reports once.
  const marked = box.get('dialog')
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  expect(box.get('dialog')).toBe(marked)
  // A permission prompt is kitchen's to report through its hook, not a dialog.
  await $.session.state({ status: 'waiting', waitingFor: 'permission prompt' })
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(false)
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  await $.session.state({ status: 'idle' })
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(false)
  expect(submitted).toEqual(['queued'])
  expect(box.has('t1.accepted')).toBe(true)
})

test('a dialog that opens right after another closes gets a marker of its own', async ($, on) => {
  const clock = mock.clock(on)
  // As after a reload during a dialog: the old load's marker is kept for the dialog still open.
  const box = mailbox(on, { dialog: '1000' })
  const gone: string[] = []
  on('session.state', (_, e) => ({ status: e.status }))
  const open = () => $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await open()
  await clock.advance(1000)
  gone.push(box.get('dialog') ?? 'none')
  expect(gone).toEqual(['1000'])
  for (let i = 0; i < 2; i++) {
    // Both within one look at the state, which never sees it closed.
    await $.session.state({ status: 'idle' })
    await open()
    await clock.advance(1000)
    const marked = box.get('dialog') ?? 'none'
    expect(gone).not.toContain(marked)
    gone.push(marked)
    await open()
    await clock.advance(2000)
    expect(box.get('dialog')).toBe(marked)
  }
})

test('a dialog marker left by an earlier load does not hold the queue', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('queued'), dialog: '1000' })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(false)
  expect(submitted).toEqual(['queued'])
})

test('a dialog Claude reports before the mod has its mailbox still holds the queue', async ($, on) => {
  const clock = mock.clock(on)
  // As after a reload during a dialog: the old load's marker is there, and the state is raised again.
  const box = mailbox(on, { 't1.json': delivery('queued'), dialog: '1000' })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(submitted).toEqual([])
  expect(box.has('t1.json') && box.has('dialog')).toBe(true)
  await $.session.state({ status: 'idle' })
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(false)
  expect(submitted).toEqual(['queued'])
})

test('a dialog marker that could not be removed goes a second later', async ($, on) => {
  const clock = mock.clock(on)
  let removals = 0
  const box = mailbox(on, {}, undefined, undefined, undefined, () => {
    if (++removals < 3) throw new Error('EIO')
  })
  const toasts: string[] = []
  on('ui.toast', (_, e) => (toasts.push(String(e.text ?? e)), { value: undefined }))
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  await $.session.state({ status: 'idle' })
  await clock.advance(2000)
  expect(box.has('dialog')).toBe(true)
  // One problem is shown once, however often it is met.
  expect(toasts).toHaveLength(1)
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(false)
})

test('a marker removal that lands late does not free a cook on its next dialog', async ($, on) => {
  const clock = mock.clock(on)
  let removals = 0
  let land = () => {}
  const box = mailbox(on, {}, undefined, undefined, undefined, () => {
    if (++removals === 1) return new Promise<void>(resolve => (land = resolve))
  })
  on('ui.toast', () => ({ value: undefined }))
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  await $.session.state({ status: 'idle' })
  // Given up on after 20 seconds, the removal is tried again.
  await clock.advance(22_000)
  expect(box.has('dialog')).toBe(false)
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  const marked = box.get('dialog')
  expect(marked).toBeDefined()
  land()
  await clock.settle()
  expect(box.has('dialog')).toBe(false)
  await clock.advance(1000)
  // The same dialog, so the same marker: kitchen reports it once.
  expect(box.get('dialog')).toBe(marked)
})

test('kitchen never finds a dialog marker empty, even when its write fails halfway', async ($, on) => {
  const clock = mock.clock(on)
  let writes = 0
  // As a full disk leaves it: the file is there, with nothing in it.
  const box = mailbox(on, {}, undefined, undefined, undefined, undefined, (name, box) => {
    if (!name.startsWith('dialog') || ++writes > 1) return
    box.set(name, '')
    throw new Error('ENOSPC')
  })
  on('ui.toast', () => ({ value: undefined }))
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  expect(writes).toBe(1)
  expect(box.has('dialog')).toBe(false)
  await clock.advance(1000)
  expect(box.get('dialog')).toBeTruthy()
})

test('kitchen never finds a Stop marker half written, even when its write fails', async ($, on) => {
  const clock = mock.clock(on)
  let writes = 0
  const box = mailbox(on, {}, undefined, undefined, undefined, undefined, (name, box) => {
    if (!name.startsWith('stopped') || ++writes > 1) return
    box.set(name, '')
    throw new Error('ENOSPC')
  })
  on('ui.toast', () => ({ value: undefined }))
  on('session.stop', (_, e) => ({ isTurnRunning: e.isTurnRunning }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.stop({ isTurnRunning: true })
  await clock.advance(1000)
  expect(writes).toBe(1)
  expect(box.has('stopped')).toBe(false)
  await clock.advance(1000)
  expect(box.get('stopped')).toBeTruthy()
})

test('a second Stop keeps the first marker, so one hold is reported once', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, {})
  on('session.stop', (_, e) => ({ isTurnRunning: e.isTurnRunning }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.stop({ isTurnRunning: true })
  await clock.advance(1000)
  const marked = box.get('stopped')
  expect(marked).toBeTruthy()
  await clock.advance(5000)
  await $.session.stop({ isTurnRunning: false })
  await clock.advance(1000)
  expect(box.get('stopped')).toBe(marked)
})

test('a Stop marker that takes long to place holds up nothing, and goes once a person has typed', async ($, on) => {
  const clock = mock.clock(on)
  let place = () => {}
  const box = mailbox(on, { 't1.json': delivery('queued') }, undefined, undefined, argv =>
    argv[2]?.endsWith('/stopped') ? new Promise<void>(resolve => (place = resolve)) : undefined)
  on('prompt.submit', (_, e) => ({ text: e.text }))
  on('session.stop', (_, e) => ({ isTurnRunning: e.isTurnRunning }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.stop({ isTurnRunning: true })
  await clock.advance(1000)
  await $.prompt.submit({ text: 'ok', origin: { kind: 'composer' }, wait: true })
  place()
  await clock.advance(1000)
  expect(box.has('t1.accepted')).toBe(true)
  await clock.advance(1000)
  expect(box.has('stopped')).toBe(false)
})

test('a session.start just after a Stop or a prompt goes by what happened, not by the marker', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { stopped: '1000', 't1.json': delivery('queued') })
  on('prompt.submit', (_, e) => ({ text: e.text }))
  on('session.stop', (_, e) => ({ isTurnRunning: e.isTurnRunning }))
  const start = () => $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  // A Stop from an earlier load still holds.
  await start()
  await clock.advance(1000)
  expect(box.has('t1.json')).toBe(true)
  await $.prompt.submit({ text: 'ok', origin: { kind: 'composer' }, wait: true })
  expect(box.has('stopped')).toBe(true)
  await start()
  await clock.advance(1000)
  expect(box.has('t1.accepted')).toBe(true)
  expect(box.has('stopped')).toBe(false)
  box.set('t2.json', delivery('later'))
  await $.session.stop({ isTurnRunning: false })
  await start()
  await clock.advance(1000)
  expect(box.has('t2.json') && box.has('stopped')).toBe(true)
})

test('a clock that never answers does not stop the dialog marker for good', async ($, on) => {
  let hang = false
  let asked = 0
  // The mock clock with one reading that never comes.
  const hanging = ((event: string, hook: (...args: unknown[]) => unknown) =>
    (on as (event: string, hook: (...args: unknown[]) => unknown) => void)(event, (...args) => {
      if (event !== 'clock.now' || !hang) return hook(...args)
      asked++
      hang = false
      return new Promise(() => {})
    })) as typeof on
  const clock = mock.clock(hanging)
  const box = mailbox(on, {})
  on('ui.toast', () => ({ value: undefined }))
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  hang = true
  await clock.advance(1000)
  expect(asked).toBe(1)
  expect(box.has('dialog')).toBe(false)
  await clock.advance(22_000)
  expect(box.has('dialog')).toBe(true)
})

test('a second session.start in one load looks for the dialog marker once a second, not twice', async ($, on) => {
  const clock = mock.clock(on)
  let looks = 0
  mailbox(on, {}, undefined, undefined, undefined, undefined, undefined, name => {
    if (name === 'dialog') looks++
  })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(looks).toBe(1)
})

test('the last check record says whether a check is held, and where', async ($, on) => {
  const clock = mock.clock(on)
  let hang = false
  const box = mailbox(on, {}, undefined, () => {
    if (hang) return new Promise<void>(() => {})
  })
  on('ui.toast', () => ({ value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(doing(box)).toBe('no check is held up')
  hang = true
  // The check of second 11 hangs, so by second 20 it has been held for 9.
  await clock.advance(10_000)
  expect(doing(box)).toBe('a check has run for about 9 s, at: listing the mailbox')
})

test('the last check record names the ticket a submit is held on', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('slow') })
  on('prompt.submit', () => new Promise(() => {}))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(doing(box)).toBe('a check has run for about 9 s, at: submitting t1')
})

test('a last check record that never lands holds up no ticket, and is tried again', async ($, on) => {
  const clock = mock.clock(on)
  let writes = 0
  const box = mailbox(on, {}, undefined, undefined, undefined, undefined, name => {
    if (name === 'tick' && ++writes === 1) return new Promise<void>(() => {})
  })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(writes).toBe(1)
  box.set('t1.json', delivery('meanwhile'))
  await clock.advance(1000)
  expect(submitted).toEqual(['meanwhile'])
  await clock.advance(29_000)
  expect(doing(box)).toBe('no check is held up')
})

test('the last check record says when a dialog holds the tickets', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, {})
  on('session.state', (_, e) => ({ status: e.status }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(10_000)
  expect(doing(box)).toBe('holding tickets for a Stop or a dialog')
})

test('the last check record tells a held touch and a held refusal from the claim itself', async ($, on) => {
  const clock = mock.clock(on)
  let held = '/usr/bin/touch'
  const box = mailbox(
    on,
    { 't1.json': delivery('one') },
    undefined,
    undefined,
    argv => {
      if (argv[0] === held) return new Promise<void>(() => {})
    },
    undefined,
    name => {
      if (name === 't2.not_submitted') return new Promise<void>(() => {})
    },
  )
  on('prompt.submit', (_, e) => ({ text: e.text }))
  on('ui.toast', () => ({ value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(doing(box)).toContain('at: marking the claim of t1')
  // The touch is given up on at second 21; from the next check the claim of t2 hangs, then its refusal.
  held = '/bin/mv'
  await clock.advance(11_000)
  box.set('t2.json', delivery('two'))
  await clock.advance(19_000)
  expect(doing(box)).toContain('at: claiming t2')
  await clock.advance(10_000)
  expect(doing(box)).toContain('at: recording the refusal of t2')
})

test('a last check record that lands late still carries the time it was taken', async ($, on) => {
  const clock = mock.clock(on)
  let land = () => {}
  let writes = 0
  const box = mailbox(on, {}, undefined, undefined, undefined, undefined, name => {
    if (name === 'tick' && ++writes === 1) return new Promise<void>(resolve => (land = resolve))
  })
  on('prompt.submit', () => new Promise(() => {}))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  box.set('t1.json', delivery('slow'))
  await clock.advance(30_000)
  const newer = box.get('tick') ?? ''
  expect(newer).toContain('at: submitting t1')
  land()
  await clock.settle()
  const late = box.get('tick') ?? ''
  expect(late).toContain('no check is held up')
  expect(parseInt(newer) - parseInt(late)).toBe(30_000)
})

test('the last check record names a held outcome write, not the submit before it', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('one') }, undefined, undefined, undefined, undefined, name => {
    if (name === 't1.accepted') return new Promise<void>(() => {})
  })
  on('prompt.submit', (_, e) => ({ text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(doing(box)).toContain('at: recording the outcome of t1')
})

test('a submit that settles after its wait ended does not rename a later check', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('first'), 't2.json': delivery('second') }, undefined, undefined, undefined, undefined, name => {
    if (name === 't1.accepted') return new Promise<void>(() => {})
  })
  let settle = () => {}
  on('prompt.submit', (_, e) => new Promise(resolve => e.text === 'first' && (settle = () => resolve({ text: e.text }))))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(70_000)
  expect(doing(box)).toContain('at: submitting t2')
  settle()
  await clock.advance(10_000)
  expect(doing(box)).toContain('at: submitting t2')
})

// As Claude does when the folder the session works in was deleted: no program can start there.
const folderGone = (_: string[], cwd?: string) => {
  if (!cwd) throw new Error('ENOENT: no such file or directory, posix_spawn')
}

test('a session whose folder was deleted still takes its tickets, and marks a dialog and a Stop', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('first') }, undefined, undefined, folderGone)
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  on('session.state', (_, e) => ({ status: e.status }))
  on('session.stop', (_, e) => ({ isTurnRunning: e.isTurnRunning }))
  await $.session.start({ cwd: '/deleted', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(submitted).toEqual(['first'])
  expect(box.has('t1.accepted')).toBe(true)
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(true)
  await $.session.stop({ isTurnRunning: true })
  await clock.advance(1000)
  expect(box.has('stopped')).toBe(true)
})

test('a claim that fails says why in the check record, until one goes through', async ($, on) => {
  const clock = mock.clock(on)
  let fail = true
  const box = mailbox(on, { 't1.json': delivery('first') }, undefined, undefined, () => {
    if (fail) throw new Error('the program could not start')
  })
  on('prompt.submit', (_, e) => ({ text: e.text }))
  on('ui.toast', () => ({ value: undefined }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(doing(box)).toContain('the last check failed at: claiming t1: ')
  expect(box.has('t1.json')).toBe(true)
  fail = false
  await clock.advance(10_000)
  expect(box.has('t1.accepted')).toBe(true)
  expect(doing(box)).toBe('no check is held up')
})

test('a claim the system refuses says why in the check record', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('first') }, undefined, undefined, () => 'mv: t1.json:\nPermission denied\n')
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(10_000)
  expect(doing(box)).toBe('the last check failed at: claiming t1: mv: t1.json: Permission denied')
})
