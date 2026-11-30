/**
 * switchAgentTransaction — 切换 Agent 事务（报告阶段 3.1）。
 *
 * invoke 成功后按序：reset session runtime → 切 Agent（含 workspace memory 恢复，
 * setActiveAgent 从 sheetAgentStates 投影）→ fetch/apply 目标 agent_status 快照
 * → 广播 agent-switched → 开 Agent sheet（可选）。快照失败只报告诊断，不伪造
 * connected；失败不改变 activeAgent（transport 错误返回判别结果，由调用方决定展示与重置 pending 状态）。
 */
import type { TransactionResult } from './transactionResult'
import { normalizeAgentStatus, type AgentStatus, type AgentStatusPayload } from '../../contracts/agentTypes.ts'

export interface SwitchAgentDeps {
  switchAgent: (agentId: string) => Promise<unknown>
  resetRuntime: () => void
  setActiveAgent: (agentId: string) => void
  fetchAgentStatus: () => Promise<AgentStatusPayload>
  applyAgentStatus: (agentId: string, status: AgentStatus) => void
  reportError: (action: string, error: unknown) => void
  /** Resolve only the operation notifications owned by this caller. */
  resolveError?: (action: string) => void
  dispatchSwitched: () => void
  /** 切换后聚焦该 Agent 的 sheet（Settings 场景可不传） */
  openAgentSheet?: (agentId: string, name: string) => void
}

// One backend Agent is active per window. Serialize the state-changing RPCs; status reads
// can overlap so a slow status response never holds up a newer navigation.
let selection: { agentId: string } | undefined
let pendingSwitch: Promise<void> | undefined

export function selectAgentIntent(agentId: string) {
  if (selection?.agentId !== agentId) selection = { agentId }
  return selection
}

export function isCurrentAgentIntent(intent: { agentId: string }): boolean {
  return selection === intent
}

export function hasPendingAgentSwitch(): boolean {
  return pendingSwitch !== undefined
}

export const supersededNavigation = { ok: false, kind: 'superseded', message: '已选择其他会话。' } as const

export async function switchAgentTransaction(
  agentId: string,
  agentName: string,
  deps: SwitchAgentDeps,
): Promise<TransactionResult<string>> {
  const intent = selectAgentIntent(agentId)
  const switchBackend = async () => {
    if (!isCurrentAgentIntent(intent)) return
    await deps.switchAgent(agentId)
    // This RPC committed, so the visible owner must follow the actual backend even if
    // the next queued switch fails. Only the winning intent can publish status or navigate.
    deps.resetRuntime()
    deps.setActiveAgent(agentId)
  }
  const switching = pendingSwitch ? pendingSwitch.then(switchBackend) : switchBackend()
  const tail = switching.catch(() => {})
  pendingSwitch = tail
  try {
    await switching
  } catch (error) {
    if (!isCurrentAgentIntent(intent)) return supersededNavigation
    deps.reportError('切换 Agent', error)
    return { ok: false, kind: 'transport', message: error instanceof Error ? error.message : '切换 Agent 失败', cause: error }
  } finally {
    if (pendingSwitch === tail) pendingSwitch = undefined
  }
  if (!isCurrentAgentIntent(intent)) return supersededNavigation
  deps.resolveError?.('切换 Agent')
  try {
    const snapshot = normalizeAgentStatus(await deps.fetchAgentStatus(), agentId)
    if (!isCurrentAgentIntent(intent)) return supersededNavigation
    deps.applyAgentStatus(agentId, snapshot)
    deps.resolveError?.('对账 Agent 状态')
  } catch (error) {
    if (!isCurrentAgentIntent(intent)) return supersededNavigation
    deps.reportError('对账 Agent 状态', error)
  }
  deps.dispatchSwitched()
  deps.openAgentSheet?.(agentId, agentName)
  return { ok: true, value: agentId }
}
