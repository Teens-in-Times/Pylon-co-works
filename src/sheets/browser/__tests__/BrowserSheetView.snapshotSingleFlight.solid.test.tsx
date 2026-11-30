// @vitest-environment jsdom
/**
 * Browser snapshot single-flight regression:
 * opening two tool panels in the same tick (or a rapid panel change replaying an
 * effect) must share one in-flight browser_snapshot request.  A duplicate
 * cross-process snapshot is both wasteful and produces duplicate console rows.
 *
 * #515：自 React 测试逐用例移植为 Solid 实体原生测试（断言集不缩减；StrictMode 措辞
 * 改为「rapid panel change」——Solid 无双挂载，single-flight 契约不变）。
 */
import { createSignal } from 'solid-js'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@solidjs/testing-library'
import type { SheetContext, SheetRecord } from '../../../workspace-sheets/sheetTypes'
import BrowserSheetView from '../BrowserSheetView.solid'
import { FakeInvoke } from '../../../test/fakeInvoke'

vi.mock('../../../infrastructure/tauri/env.ts', () => ({ IS_TAURI: true, hasTauriRuntime: () => true }))

const { invokeRef } = vi.hoisted(() => ({
  invokeRef: { current: null as null | ((cmd: string, args?: Record<string, unknown>) => Promise<unknown>) },
}))
vi.mock('@tauri-apps/api/core', async () => {
  const { tauriCoreMock } = await import('../../../test-utils/tauriCoreMock')
  return tauriCoreMock((cmd, args) => invokeRef.current!(cmd, args))
})
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn().mockResolvedValue(() => {}) }))

class MockResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}
vi.stubGlobal('ResizeObserver', MockResizeObserver)

const sheet: SheetRecord = { id: 'browser-snapshot', kind: 'browser', title: 'Browser', createdAt: 0, lastFocusedAt: 0 }
const ctx: SheetContext = {
  openSheet: vi.fn(), focusSheet: vi.fn(), closeSheet: vi.fn(), activeSession: null,
  selectSession: vi.fn(), openProfileEdit: vi.fn(), openSessionSettings: vi.fn(),
  sidebarCollapsed: false, rightInset: 0,
  sessionSource: () => null, sessionBySource: () => undefined,
}

afterEach(() => cleanup())

describe('Browser page snapshot single-flight', () => {
  let fakeInvoke: FakeInvoke

  beforeEach(() => {
    fakeInvoke = new FakeInvoke()
    invokeRef.current = (cmd, args) => fakeInvoke.invoke(cmd, args)
  })

  it('coalesces concurrent panel-triggered snapshot calls', async () => {
    let releaseSnapshot: ((value: unknown) => void) | undefined
    const snapshotPromise = new Promise(resolve => { releaseSnapshot = resolve })
    fakeInvoke.registerMany({
      browser_status: () => Promise.resolve({
        instanceId: 1, phase: 'ready', url: 'https://example.com', title: 'Example', zoomPercent: 90,
        activeTabId: 1, tabs: [{ id: 1, url: 'https://example.com', title: 'Example' }],
      }),
      browser_snapshot: () => snapshotPromise,
      browser_set_bounds: () => Promise.resolve({}),
      browser_close: () => Promise.resolve({}),
    })

    const [ctxSignal] = createSignal<SheetContext>(ctx)
    render(() => <BrowserSheetView sheet={sheet} ctx={ctxSignal()} />)
    await screen.findByRole('button', { name: '下载' })

    fireEvent.click(screen.getByRole('button', { name: '下载' }))
    fireEvent.click(screen.getByRole('button', { name: '控制台' }))

    await waitFor(() => expect(fakeInvoke.calls.filter(call => call.cmd === 'browser_snapshot')).toHaveLength(1))
    releaseSnapshot?.({ url: 'https://example.com', text: 'ok', links: [] })
    await waitFor(() => expect(fakeInvoke.calls.filter(call => call.cmd === 'browser_snapshot')).toHaveLength(1))
  })

  it('keeps late snapshots out of another tab and a later load of the same URL', async () => {
    const url = 'https://example.com/page'
    const tabs = [
      { id: 1, title: 'Page A', url, documentRevision: 1 },
      { id: 2, title: 'Page B', url, documentRevision: 1 },
    ]
    const status = (id: number) => ({
      instanceId: id, activeTabId: id, phase: 'ready', title: tabs[id - 1].title,
      url, tabs: tabs.map(tab => ({ ...tab })), zoomPercent: 90,
    })
    const reads: Array<(value: unknown) => void> = []
    fakeInvoke.registerMany({
      browser_status: () => Promise.resolve(status(1)),
      browser_select_tab: () => Promise.resolve(status(2)),
      browser_reload: () => {
        tabs[1].documentRevision++
        return Promise.resolve(status(2))
      },
      browser_snapshot: () => new Promise(resolve => { reads.push(resolve) }),
      browser_set_bounds: () => Promise.resolve({}),
      browser_close: () => Promise.resolve({}),
    })
    render(() => <BrowserSheetView sheet={sheet} ctx={ctx} />)
    await screen.findByRole('tab', { name: 'Page A' })
    fireEvent.click(screen.getByRole('button', { name: '控制台' }))
    await waitFor(() => expect(reads).toHaveLength(1))
    fireEvent.click(screen.getByRole('tab', { name: 'Page B' }))
    await waitFor(() => expect(screen.getByRole('tab', { name: 'Page B' }).getAttribute('aria-selected')).toBe('true'))
    fireEvent.click(screen.getByRole('button', { name: '刷新快照' }))
    await waitFor(() => expect(reads).toHaveLength(2))
    reads[1]({ tabId: 2, documentRevision: 1, url, text: 'current B', links: [] })
    reads[0]({ tabId: 1, documentRevision: 1, url, text: 'stale A', links: [] })
    await waitFor(() => expect(screen.getAllByText(/9 chars/).length).toBeGreaterThan(0))
    fireEvent.click(screen.getByRole('button', { name: 'Agent' }))
    const build = () => {
      fireEvent.click(screen.getByRole('button', { name: '生成上下文' }))
      return (screen.getByRole('textbox', { name: '问 AI 消息草稿' }) as HTMLTextAreaElement).value
    }
    expect(build()).toContain('current B')
    expect(build()).not.toContain('stale A')
    fireEvent.click(screen.getByRole('button', { name: '刷新' }))
    await waitFor(() => expect(fakeInvoke.calls.some(call => call.cmd === 'browser_reload')).toBe(true))
    await waitFor(() => expect(build()).not.toContain('current B'))
  })
})
