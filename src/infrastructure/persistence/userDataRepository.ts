/**
 * userDataRepository — 用户数据（Profile/Session/activeProfileId）后端持久化 client
 * （ISSUE-14 W5 消费侧：Tauri 模式 identityStore mutation 写穿 versioned user store）。
 *
 * 分层：identityStore → UserDataRepository → tauri adapter(typed invoke)
 *       → Rust user_data_load / user_data_save → UserDataService → UserDataStore。
 *
 * 写穿语义（W5 最小闭环，W6 再接 hydration/读回）：
 * - per-key 串行队列 + 尾部合并：同一 key 至多一个在飞写；在飞期间的新 envelope 覆盖
 *   待写批次（latest wins，旧写不覆盖新写；不产生乱序落库）。
 * - revision baseline：首次保存前先读后端当前 revision 作为 expected 基准；每次成功
 *   保存以返回 revision 推进 baseline；expected 不匹配（跨写者）→ 后端返回
 *   user_data_revision_conflict，旧写被拒不覆盖新写，错误可见上报。
 * - 同一 key 的 load 是写合并边界。不可用可有界重试，冲突需先显式重读。
 *
 * browser 模式由 identityStore 同步持久化到 localStorage。
 */
import { IS_TAURI } from '../tauri/env'
import { wireErrorParts } from '../tauri/errorPayload'

export type UserDataKey = 'profiles' | 'sessions'

/** 已存储 envelope 的 wire 形状（后端 UserDataEnvelope camelCase；payload 自描述含 version）。 */
export interface UserDataEnvelope {
  version: number
  revision: number
  payload: Record<string, unknown>
}

/** 保存结果 wire 形状（后端 UserDataSaveResult）：新 revision（后续 expected 基准）。 */
export interface UserDataSaveResult {
  revision: number
}

/** 写失败结构化错误：code 供分支（user_data_revision_conflict / user_data_unavailable / user_data_corrupt）。 */
export class UserDataRepositoryError extends Error {
  readonly code: string | undefined
  constructor(code: string | undefined, message: string) {
    super(message)
    this.name = 'UserDataRepositoryError'
    this.code = code
  }
}

/** Tauri invoke 拒绝值（后端 {code,message} 结构化错误）→ UserDataRepositoryError。 */
export function asUserDataRepositoryError(error: unknown): UserDataRepositoryError {
  if (error instanceof UserDataRepositoryError) return error
  const parts = wireErrorParts(error)
  return new UserDataRepositoryError(parts.code, parts.message)
}

/** invoke 失败必须以 reject 传播（归一化，不得把失败变成功）。 */
export function rejectUserDataError(error: unknown): never {
  throw asUserDataRepositoryError(error)
}

// ── user_data_unavailable 有界重试（治"启动早期 service 未就绪→写穿失败→后端缺会话"）──
// 后端 user_data_service 由 tokio::spawn 异步初始化（create_dir + open_db + migrate），
// 启动早期前端 fire-and-forget 写穿会撞上槽位为 None → user_data_unavailable。
// SQLite 是 Tauri 模式唯一权威；这里对 unavailable 有界重试，避免正常 mutation 因
// 瞬时 service 抖动进入 unsynced。若最终失败，上层进入 degraded-readonly 并重读权威。
const MAX_SAVE_RETRY = 12
const RETRY_DELAY_MS = 300

function sleepFor(ms: number): Promise<void> {
  return new Promise(resolve => { globalThis.setTimeout(resolve, ms) })
}

function isUnavailable(error: unknown): boolean {
  return asUserDataRepositoryError(error).code === 'user_data_unavailable'
}

/** 延迟加载 Tauri invoke（仅 Tauri 模式执行；browser 模式永不执行）。
 *  缓存 in-flight promise：profiles/sessions 两条串行链可能同一微任务并发
 *  首次加载，并发 import 同一模块在部分 runner 下会竞态失败。 */
let invokeModulePromise: Promise<typeof import('@tauri-apps/api/core')> | null = null
async function loadInvoke(): Promise<typeof import('@tauri-apps/api/core')> {
  invokeModulePromise ??= import('@tauri-apps/api/core')
  return invokeModulePromise
}

/** I14-W7：Profile 删除结果（后端单事务 fallback/重绑定/activeProfileId）。 */
export interface ProfileDeleteResult {
  fallback: string
  profilesRevision: number
  sessionsRevision: number | null
}

/** 用户数据持久化 client（load/save/deleteProfile）。 */
export interface UserDataRepository {
  /** 读取 key 对应 envelope；无数据返回 null（顺带推进 revision baseline）。 */
  load(key: UserDataKey, accept?: (envelope: UserDataEnvelope | null) => void): Promise<UserDataEnvelope | null>
  /** 保存 envelope（自描述含 version）；返回最新 revision。 */
  save(key: UserDataKey, envelope: Record<string, unknown>, changedSession?: { id: string }): Promise<number>
  /** I14-W7：后端原子删除 Profile（fallback/重绑定/activeProfileId 单事务）。 */
  deleteProfile(profileId: string): Promise<ProfileDeleteResult>
  /** 等待全部 per-key 串行链落定（关闭前 flush / 测试收敛）。 */
  flush(): Promise<void>
}

interface Write {
  envelope: Record<string, unknown>
  changedSession?: { id: string }
}

interface KeyQueue {
  baseline: number | null
  tail: { write: Write; result: Promise<number> } | null
  retry: Write | null
  chain: Promise<void>
  lastError: unknown
}

function keyQueue(): KeyQueue {
  return { baseline: null, tail: null, retry: null, chain: Promise.resolve(), lastError: null }
}

export function tauriUserDataRepository(): UserDataRepository {
  const queues = { profiles: keyQueue(), sessions: keyQueue() }

  const loadImpl = async (key: UserDataKey): Promise<UserDataEnvelope | null> => {
    const { invoke } = await loadInvoke()
    return invoke<UserDataEnvelope | null>('user_data_load', { key }).catch(rejectUserDataError)
  }

  async function persist(key: UserDataKey, queue: KeyQueue, write: Write): Promise<number> {
    const { invoke } = await loadInvoke()
    for (let attempt = 1; ; attempt++) {
      try {
        if (queue.baseline === null) queue.baseline = (await loadImpl(key))?.revision ?? 0
        const save = (payload: Record<string, unknown>) => invoke<UserDataSaveResult>('user_data_save', {
          key, payload, expectedRevision: queue.baseline,
        }).catch(rejectUserDataError)
        let result: UserDataSaveResult
        if (write.changedSession && queue.baseline > 0) {
          try {
            result = await save({ replaceSession: write.changedSession })
          } catch (error) {
            // Older rows can have ids that normalize during hydration. Keep the same CAS fence.
            if (asUserDataRepositoryError(error).code !== 'user_data_not_found') throw error
            result = await save(write.envelope)
          }
        } else {
          result = await save(write.envelope)
        }
        queue.baseline = result.revision
        return result.revision
      } catch (error) {
        if (!isUnavailable(error) || attempt >= MAX_SAVE_RETRY) throw error
        await sleepFor(RETRY_DELAY_MS)
      }
    }
  }

  function scheduleSave(key: UserDataKey, write: Write): Promise<number> {
    const queue = queues[key]
    if (queue.tail) {
      // Different rows (or a whole-envelope operation) need the latest complete snapshot.
      if (write.changedSession?.id !== queue.tail.write.changedSession?.id) write.changedSession = undefined
      queue.tail.write = write
      return queue.tail.result
    }
    const batch = { write, result: Promise.resolve(0) }
    batch.result = queue.chain.then(async () => {
      if (queue.tail === batch) queue.tail = null
      if (queue.lastError && !isUnavailable(queue.lastError)) throw queue.lastError
      try {
        // A failed earlier row must be included when a newer write supersedes it.
        if (queue.retry) batch.write.changedSession = undefined
        const revision = await persist(key, queue, batch.write)
        queue.retry = null
        queue.lastError = null
        return revision
      } catch (error) {
        queue.retry = isUnavailable(error) ? batch.write : null
        queue.lastError = error
        throw error
      }
    })
    queue.tail = batch
    queue.chain = batch.result.then(() => {}, () => {})
    return batch.result
  }

  return {
    load(key, accept) {
      const queue = queues[key]
      queue.tail = null
      const run = queue.chain.then(async () => {
        const envelope = await loadImpl(key)
        // A reconciler applies the snapshot before releasing queued writes to its new
        // revision. If the view changed during the read it can reject the stale result.
        accept?.(envelope)
        queue.baseline = envelope?.revision ?? 0
        queue.retry = null
        queue.lastError = null
        return envelope
      })
      queue.chain = run.then(() => {}, () => {})
      return run
    },
    save(key, envelope, changedSession) {
      return scheduleSave(key, { envelope, changedSession })
    },
    deleteProfile(profileId) {
      const partitions = Object.values(queues)
      for (const queue of partitions) queue.tail = null
      const run = Promise.all(partitions.map(queue => queue.chain)).then(async () => {
        for (const queue of partitions) if (queue.lastError) throw queue.lastError
        const { invoke } = await loadInvoke()
        // Keep previous baselines until the caller reloads. Stale saves queued during deletion must fail CAS.
        return invoke<ProfileDeleteResult>('user_profile_delete', { profileId }).catch(rejectUserDataError)
      })
      for (const queue of partitions) queue.chain = run.then(() => {}, () => {})
      return run
    },
    async flush() {
      await Promise.all(Object.values(queues).map(queue => queue.chain))
      for (const key of ['profiles', 'sessions'] as const) {
        const queue = queues[key]
        if (queue.retry && !queue.tail) void scheduleSave(key, queue.retry).catch(() => {})
      }
      await Promise.all(Object.values(queues).map(queue => queue.chain))
      const failures = Object.values(queues).map(queue => queue.lastError).filter(Boolean)
      if (failures.length === 1) throw failures[0]
      if (failures.length > 1) throw new AggregateError(failures, '多个用户数据分区写穿失败')
    },
  }
}

/** composition root 选择器：Tauri 走后端 versioned user store；否则 null（browser 模式
 * identityStore 直接同步读写 localStorage，不经本仓库）。 */
export function selectUserDataRepository(): UserDataRepository | null {
  return IS_TAURI ? tauriUserDataRepository() : null
}
