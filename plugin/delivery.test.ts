import { expect, mock, test } from 'claude-code/testing'

const BOX = '/k/agents/x/mailbox'

// A mailbox in memory beneath the mod: file name to contents. `listed` runs after each listing.
function mailbox(
  on: Parameters<Parameters<typeof test>[1]>[1],
  files: Record<string, string>,
  listed = (_: Map<string, string>) => {},
) {
  const box = new Map(Object.entries(files))
  mock.env(on, { KITCHEN_INSTANCE: '/k', KITCHEN_EXECUTION: 'x' })
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  on('session.version', () => ({ value: { version: 'test' } }))
  on('fs.list', () => {
    const value = [...box.keys()].map(name => ({ name, kind: 'file' as const, size: 0, mtimeMs: 0 }))
    listed(box)
    return { value }
  })
  on('fs.read', (_, e) => ({ value: box.get(e.path.slice(BOX.length + 1)) ?? '' }))
  on('fs.write', (_, e) => (box.set(e.path.slice(BOX.length + 1), e.text), { value: undefined }))
  on('fs.exists', (_, e) => ({ value: box.has(e.path.slice(BOX.length + 1)) }))
  on('fs.remove', (_, e) => (box.delete(e.path.slice(BOX.length + 1)), { value: undefined }))
  on('process.run', (_, e) => {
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
  // The held submit is never refused; the next delivery goes ahead of it.
  expect(submitted).toEqual(['first', 'second'])
  expect(box.has('t2.accepted')).toBe(true)
  expect(box.has('t1.accepted') || box.has('t1.refused')).toBe(false)
  settle()
  await clock.settle()
  expect(box.has('t1.accepted')).toBe(true)
  expect(box.has('t1.refused')).toBe(false)
})

test('a delivery that names another session is refused without a submit', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': JSON.stringify({ execution: 'other', text: 'not yours' }) })
  const submitted: string[] = []
  on('prompt.submit', (_, e) => (submitted.push(e.text), { text: e.text }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(submitted).toEqual([])
  expect(box.get('t1.refused')).toBe('the delivery names another session')
  expect(box.has('t1.accepted')).toBe(false)
})

test('a delivery a prompt hook drops is refused with the hook reason', async ($, on) => {
  const clock = mock.clock(on)
  const box = mailbox(on, { 't1.json': delivery('dropped') })
  on('prompt.submit', () => ({ drop: 'blocked by policy' }))
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
  await clock.advance(1000)
  expect(box.get('t1.refused')).toBe('a prompt hook dropped it: blocked by policy')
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
  // A permission prompt is kitchen's to report through its hook, not a dialog.
  await $.session.state({ status: 'waiting', waitingFor: 'permission prompt' })
  expect(box.has('dialog')).toBe(false)
  await $.session.state({ status: 'waiting', waitingFor: 'dialog open' })
  await $.session.state({ status: 'idle' })
  await clock.advance(1000)
  expect(box.has('dialog')).toBe(false)
  expect(submitted).toEqual(['queued'])
  expect(box.has('t1.accepted')).toBe(true)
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
