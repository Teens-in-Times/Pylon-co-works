import { describe, expect, it, vi } from 'vitest'
import type { CanonicalEventRow } from '../../domains/events/canonicalEventRow.ts'
import { CanonicalEventCursor, CanonicalEventCursorError } from '../../infrastructure/events/canonicalEventCursor.ts'

const OWNER_KEY = '["p1","peri","local:s1"]'

function event(sequence: number): CanonicalEventRow {
  return {
    eventId: `${OWNER_KEY}#${sequence}`,
    owner: { profileId: 'p1', agentId: 'peri', localSessionId: 'local:s1' },
    clientGeneration: 1,
    sequence,
    occurredAt: '2026-08-20T00:00:00.000Z',
    receivedAt: '2026-08-20T00:00:00.000Z',
    eventType: 'assistant.text.delta',
    payloadVersion: 1,
    typedPayload: { text: String(sequence) },
    rawPayload: { source: 'local:s1', update: { sessionUpdate: 'agent_message_chunk', content: { text: String(sequence) } } },
  }
}

describe('CanonicalEventCursor', () => {
  it('serializes concurrent notifications and suppresses duplicates', async () => {
    const cursor = new CanonicalEventCursor({ list: vi.fn() })
    const applied: number[] = []
    await Promise.all([
      cursor.accept(event(1), async row => { await Promise.resolve(); applied.push(row.sequence) }),
      cursor.accept(event(2), row => { applied.push(row.sequence) }),
      cursor.accept(event(2), row => { applied.push(row.sequence) }),
    ])
    expect(applied).toEqual([1, 2])
    expect(cursor.cursor(OWNER_KEY)).toBe(2)
  })

  it('recovers a gap from the same journal before applying the current notification', async () => {
    const list = vi.fn().mockResolvedValue({ events: [event(2), event(3)], nextBeforeSequence: 2 })
    const cursor = new CanonicalEventCursor({ list })
    cursor.seed(OWNER_KEY, 1)
    const applied: Array<[number, boolean]> = []
    await cursor.accept(event(3), (row, current) => { applied.push([row.sequence, current]) })
    expect(applied).toEqual([[2, false], [3, true]])
    expect(list).toHaveBeenCalledWith(OWNER_KEY, 4, 2)
  })

  it.each([
    ['forget', 0, []],
    ['seed-ahead', 10, []],
    ['seed-mid-range', 4, [4]],
  ] as const)('rechecks owner and water mark after a pending journal read: %s', async (action, expected, published) => {
    let release!: (page: { events: CanonicalEventRow[]; nextBeforeSequence: null }) => void
    const list = vi.fn(() => new Promise<{ events: CanonicalEventRow[]; nextBeforeSequence: null }>(resolve => { release = resolve }))
    const cursor = new CanonicalEventCursor({ list })
    cursor.seed(OWNER_KEY, 1)
    const applied: number[] = []
    const pending = cursor.accept(event(4), row => { applied.push(row.sequence) })
    await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(1))
    if (action === 'forget') cursor.forget(OWNER_KEY)
    else cursor.seed(OWNER_KEY, action === 'seed-ahead' ? 10 : 3)
    release({ events: [event(2), event(3), event(4)], nextBeforeSequence: null })
    expect(await pending).toBe(action !== 'forget')
    expect(applied).toEqual(published)
    expect(cursor.cursor(OWNER_KEY)).toBe(expected)
  })

  it('a discarded async consumer cannot overwrite the replacement owner cursor', async () => {
    const cursor = new CanonicalEventCursor({ list: vi.fn() })
    let release!: () => void
    const consuming = vi.fn(() => new Promise<void>(done => { release = done }))
    const old = cursor.accept(event(1), consuming)
    await vi.waitFor(() => expect(consuming).toHaveBeenCalledTimes(1))
    cursor.forget(OWNER_KEY)
    cursor.seed(OWNER_KEY, 8)
    release()
    expect(await old).toBe(false)
    expect(cursor.cursor(OWNER_KEY)).toBe(8)
  })

  it('does not advance past an incomplete journal range', async () => {
    const cursor = new CanonicalEventCursor({
      list: vi.fn().mockResolvedValue({ events: [event(3)], nextBeforeSequence: 3 }),
    })
    cursor.seed(OWNER_KEY, 1)
    const error = await cursor.accept(event(3), () => {}).catch(value => value)
    expect(error).toBeInstanceOf(CanonicalEventCursorError)
    expect(error).toMatchObject({ code: 'canonical_gap_unrecoverable' })
    expect(cursor.cursor(OWNER_KEY)).toBe(1)
  })

  it('rejects malformed committed rows without invoking the consumer', async () => {
    const consume = vi.fn()
    const cursor = new CanonicalEventCursor({ list: vi.fn() })
    const error = await cursor.accept({ ...event(1), eventId: 'wrong' }, consume).catch(value => value)
    expect(error).toMatchObject({ code: 'canonical_event_invalid' })
    expect(consume).not.toHaveBeenCalled()
  })
})
