/**
 * removeSessionTransaction — 删除会话事务（报告阶段 3.2 + I14-W7 + DEL-03 §5.13 本地优先）。
 *
 * DEL-03（§5.13）本地优先删除顺序：不再以远端 close 结果决定是否删除——
 *   本地删除（OwnerKey 校验 → deleting tombstone → 本地事务删除用户记录/消息）→
 *   markDeleted（主动 cancel 调度器未落盘写，DEL-04）→ 清理 UI/localStorage →
 *   远端 close best effort（失败仅报告，不阻断本地删除）→
 *   agent 侧 session/delete best effort（#398，close 之后清 agent 持久记录，
 *   失败仅报告）→
 *   终态化（deleting → deleted，best effort）。
 * 本地删除失败仍返回 transport（可重试），本地会话保留；远端 close/delete/finalize
 * 失败不回滚已完成的本地删除。UI 收尾（关对话框/选中态）由调用方在 ok 后处理。
 */
import { sessionHistoryOwner } from '../../domains/session/owner.ts'
import type { Session } from '../../domains/identity/identityStore'
import type { TransactionResult } from './transactionResult'
import { toCanonicalOwnerKey } from '../../domains/events/eventSchema'

export function sessionDurableOwnerKey(session: Session): string {
  return toCanonicalOwnerKey(sessionHistoryOwner(session))
}

export interface RemoveSessionDeps {
  findSession: (id: string) => Session | undefined
  /** DEL-03（§5.13 步骤 1-4）：本地优先删除（OwnerKey 校验 + deleting tombstone + 本地事务删除）；失败 → 可重试错误 */
  deleteSessionLocal: (session: Session) => Promise<unknown>
  /** DEL-04（§5.13）：删除终态——主动 cancel/mark deleted（清调度器 timer/dirty/revision 并
   *  拒绝该 session 的迟到写）；dispose() 只清 dirty 不是删除语义，必须显式调用 */
  markSessionDeleted: (sessionId: string) => void
  /** OWNER-02：close 目标 owner 由 session 携带（agentId + source 一并传递，绝不取 activeAgent）——best effort，失败仅报告 */
  closeSession: (session: Session) => Promise<unknown>
  /**
   * #398：agent 侧会话删除（session/delete，官方 best-effort 语义）——close 之后
   * 调用（先停活跃工作再清持久记录）。可选：未注入（periId 缺失的纯本地会话、
   * 旧调用方）时跳过。失败仅报告，不阻断本地删除；调用方自行判定 periId 缺失
   * 时 resolve 以跳过 RPC。
   */
  deleteSessionRemote?: (session: Session) => Promise<unknown>
  /** DEL-03 终态化：deleting → deleted（best effort，失败仅报告） */
  finalizeSessionDelete: (session: Session) => Promise<unknown>
  removeSession: (id: string) => void | Promise<void>
  clearMessages: (id: string) => void
  reportError: (action: string, error: unknown) => void
  /** API 1.3 生命周期通知:GUI 删除路径的 closing→deleting→deleted→closed 序列(观察语义)。 */
  notifySessionHook?: (anchor: 'session.closing' | 'session.deleting' | 'session.deleted' | 'session.closed', session: Session) => Promise<void>
}

export async function removeSessionTransaction(id: string, deps: RemoveSessionDeps): Promise<TransactionResult<string>> {
  const session = deps.findSession(id)
  if (!session) return { ok: false, kind: 'validation', message: '会话不存在' }
  const notifyHook = (anchor: 'session.closing' | 'session.deleting' | 'session.deleted' | 'session.closed') =>
    deps.notifySessionHook?.(anchor, session) ?? Promise.resolve()
  // 生命周期通知:删除发起即 closing(观察语义,不阻断删除)。
  await notifyHook('session.closing')
  // DEL-03（§5.13 本地优先）：先本地删除（OwnerKey 校验 → deleting tombstone → 本地事务删除）——失败可重试，本地会话保留
  try {
    await deps.deleteSessionLocal(session)
  } catch (error) {
    deps.reportError('删除会话记录', error)
    return { ok: false, kind: 'transport', message: error instanceof Error ? error.message : '删除会话失败', cause: error }
  }
  // DEL-04：在任何异步钩子或权威列表读取前封住迟到的 canonical 写。
  deps.markSessionDeleted(id)
  await notifyHook('session.deleting')
  let result: TransactionResult<string> = { ok: true, value: id }
  try {
    await deps.removeSession(id)
  } catch (error) {
    result = { ok: false, kind: 'mismatch', message: '会话已删除，列表刷新失败', cause: error }
    deps.reportError('读取删除后的会话列表', error)
  }
  deps.clearMessages(id)
  await notifyHook('session.deleted')
  // §5.13 远端 close best effort：失败仅报告，不阻断本地删除
  try {
    await deps.closeSession(session)
  } catch (error) {
    deps.reportError('关闭会话', error)
  }
  // #398：agent 侧会话删除（session/delete）best effort——close 之后清 agent 持久
  // 记录；失败仅报告，不阻断本地删除（skipped 由后端返回而非 reject）。
  try {
    await deps.deleteSessionRemote?.(session)
  } catch (error) {
    deps.reportError('删除 Agent 侧会话', error)
  }
  // §5.13 终态化：deleting → deleted（best effort，失败仅报告；tombstone 保持 deleting 仍 gate 迟到写）
  try {
    await deps.finalizeSessionDelete(session)
  } catch (error) {
    deps.reportError('确认删除', error)
  }
  await notifyHook('session.closed')
  return result
}
