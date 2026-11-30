import type { PersistedProfile } from './profilePersistence.ts'
import type { Session, Turn } from './identityStore.ts'
import { normalizePluginNamespaceRoot } from '../pluginData/pluginNamespace.ts'
import { normalizeSessionCreationSnapshot } from '../../plugin-runtime/session-creation/compileSessionCreationSnapshot.ts'
import type { SessionCreationSnapshot } from '../../plugin-runtime/session-creation/sessionCreationTypes.ts'

// H2：DTO 单源——Session 定义在 identityStore（域类型），持久化层引用之；
// PersistedProfile 定义在 profilePersistence。删除逐字节重复的本地声明，
// normalizeSession 的返回类型 = Session 后，新增字段漏归一化即编译期报错。
export type PersistedSession = Session

export const SESSION_SCHEMA_VERSION = 3
export const SESSION_STORAGE_KEY = 'pylon-sessions'
export const LEGACY_SESSION_STORAGE_KEY = 'prism-sessions'

/** v1 遗留会话形状（无 agentId）：迁移时用于 owner 推断；无法唯一确定时进入 needs-owner-resolution */
export interface LegacySession {
  id: string
  periId?: string
  name: string
  source: string
  profileId: string
  /** Original canonical journal owner after a profile rebind. */
  historyProfileId?: string
  pinned?: boolean
  createdAt: number
  lastActiveAt: number
  lastReplyAt?: number
  archivedAt?: number
  platform: string
  workdir: string
  /** CWD-03：Workspace 实体绑定（可选；legacy 会话无此字段） */
  workspaceId?: string
  sessionPrompt: string
  skills: string[]
  hooks: string[]
  /** M2：启用的 commandSet 插件 id；旧数据缺省。 */
  commandSetPlugins?: string[]
  autoName: string
  metadata?: Record<string, Record<string, unknown>>
  context?: Record<string, Record<string, unknown>>
  creationSnapshot?: SessionCreationSnapshot
}

/**
 * owner 推断提示（ISSUE-01 v1 迁移，强度从强到弱）：
 * 1. 唯一 Agent 下的 periId（经 activeSessionByAgent → session.periId 反查）；
 * 2. workspace agent sheet 对 sessionId 的明确引用（activeSessionByAgent）；
 * 3. 唯一 Agent runtime 中的 source（sourcesByAgent，持久层迁移时通常为空，
 *    由恢复选择流程在运行时补充）。
 */
export interface OwnerHints {
  activeSessionByAgent: Record<string, string | undefined>
  sourcesByAgent?: Record<string, readonly string[]>
}

export type SessionHydrationResult =
  | { kind: 'ready'; sessions: Session[]; turns?: Turn[] }
  | { kind: 'needs-owner-resolution'; sessions: Session[]; unresolved: LegacySession[]; turns?: Turn[] }
  | { kind: 'corrupt'; message: string }

interface SessionEnvelope {
  version: typeof SESSION_SCHEMA_VERSION
  // CR-001：mutation 持久化会把未定 owner 的 legacy 会话（不补 agentId）并入同一 envelope
  // 写盘（persistSessionsWithUnresolved），故元素是 v2 会话与 legacy 形状的并集
  sessions: Array<PersistedSession | LegacySession>
  turns?: Turn[]
}

interface StorageLike {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

const text = (value: unknown, fallback = '') => typeof value === 'string' ? value : fallback
const stringList = (value: unknown) => Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : []
const timestamp = (value: unknown, fallback = 0) => typeof value === 'number' && Number.isFinite(value) ? value : fallback

function normalizeLegacySession(value: unknown, profiles: PersistedProfile[]): LegacySession | null {
  if (!value || typeof value !== 'object') return null
  const raw = value as Record<string, unknown>
  const id = text(raw.id).trim()
  if (!id) return null

  const name = text(raw.name, `session-${id}`).trim() || `session-${id}`
  const validProfileId = text(raw.profileId)
  const profileId = profiles.some(profile => profile.id === validProfileId)
    ? validProfileId
    : (profiles[0]?.id || '')
  const createdAt = timestamp(raw.createdAt)
  const commandSetPlugins = stringList(raw.commandSetPlugins)
  const periId = text(raw.periId) || undefined
  const workspaceId = text(raw.workspaceId) || undefined
  const creationSnapshot = normalizeSessionCreationSnapshot(raw.creationSnapshot)
  const historyProfileId = text(raw.historyProfileId) || (validProfileId !== profileId ? validProfileId : '')

  return {
    id,
    ...(periId ? { periId } : {}),
    name,
    source: text(raw.source).trim() || `local:${id}`,
    profileId,
    ...(historyProfileId ? { historyProfileId } : {}),
    ...(raw.pinned === true ? { pinned: true } : {}),
    createdAt,
    lastActiveAt: timestamp(raw.lastActiveAt, createdAt),
    ...(typeof raw.lastReplyAt === 'number' && Number.isFinite(raw.lastReplyAt) ? { lastReplyAt: raw.lastReplyAt } : {}),
    ...(typeof raw.archivedAt === 'number' && Number.isFinite(raw.archivedAt) ? { archivedAt: raw.archivedAt } : {}),
    platform: text(raw.platform, 'local'),
    workdir: text(raw.workdir),
    ...(workspaceId ? { workspaceId } : {}),
    sessionPrompt: text(raw.sessionPrompt),
    skills: stringList(raw.skills),
    hooks: stringList(raw.hooks),
    // 旧数据缺省 = 不落字段（resolver 按"全部 active"处理）；显式空数组不写回。
    ...(commandSetPlugins.length > 0 ? { commandSetPlugins } : {}),
    autoName: text(raw.autoName),
    // 旧数据没有这个键 → 不落字段（缺省 = 用户没改过名，显示让位给 Agent 标题）。
    ...(raw.renamedByUser === true ? { renamedByUser: true } : {}),
    ...(raw.metadata !== undefined ? { metadata: normalizePluginNamespaceRoot(raw.metadata) } : {}),
    ...(raw.context !== undefined ? { context: normalizePluginNamespaceRoot(raw.context) } : {}),
    ...(creationSnapshot ? { creationSnapshot } : {}),
  }
}

function normalizeTurn(value: unknown): Turn | null {
  if (!value || typeof value !== 'object') return null
  const raw = value as Record<string, unknown>
  const id = text(raw.id).trim()
  const sessionId = text(raw.sessionId).trim()
  if (!id || !sessionId) return null
  const startedAt = timestamp(raw.startedAt)
  return {
    id,
    sessionId,
    startedAt,
    ...(typeof raw.endedAt === 'number' && Number.isFinite(raw.endedAt) ? { endedAt: raw.endedAt } : {}),
    metadata: normalizePluginNamespaceRoot(raw.metadata),
    context: normalizePluginNamespaceRoot(raw.context),
  }
}

/** 兼容旧数据：接受裸数组（旧版 sessionInput 曾允许）与 v1/v2 envelope；其余视为损坏 */
function parseEnvelope(value: unknown): { sessions: unknown[]; turns: unknown[] } | null {
  if (Array.isArray(value)) return { sessions: value, turns: [] }
  if (!value || typeof value !== 'object') return null
  const envelope = value as Record<string, unknown>
  if (envelope.version !== 1 && envelope.version !== 2 && envelope.version !== 3) return null
  if (!Array.isArray(envelope.sessions)) return null
  return { sessions: envelope.sessions, turns: Array.isArray(envelope.turns) ? envelope.turns : [] }
}

function buildOwnerResolver(sessions: LegacySession[], hints: OwnerHints): (session: LegacySession) => string | undefined {
  const periIdAgents = new Map<string, Set<string>>()
  const sessionIdAgents = new Map<string, Set<string>>()
  for (const [agentId, activeSessionId] of Object.entries(hints.activeSessionByAgent)) {
    if (!activeSessionId) continue
    const referenced = sessions.find(session => session.id === activeSessionId)
    if (referenced?.periId) {
      let set = periIdAgents.get(referenced.periId)
      if (!set) { set = new Set(); periIdAgents.set(referenced.periId, set) }
      set.add(agentId)
    }
    let sidSet = sessionIdAgents.get(activeSessionId)
    if (!sidSet) { sidSet = new Set(); sessionIdAgents.set(activeSessionId, sidSet) }
    sidSet.add(agentId)
  }

  return (session) => {
    if (session.periId) {
      const agents = periIdAgents.get(session.periId)
      if (agents && agents.size === 1) return [...agents][0]
    }
    const sidAgents = sessionIdAgents.get(session.id)
    if (sidAgents && sidAgents.size === 1) return [...sidAgents][0]
    if (hints.sourcesByAgent) {
      const matches = Object.entries(hints.sourcesByAgent)
        .filter(([, sources]) => sources.includes(session.source))
        .map(([agentId]) => agentId)
      if (matches.length === 1) return matches[0]
    }
    return undefined
  }
}

export function normalizeSessions(value: unknown, profiles: PersistedProfile[], hints?: OwnerHints): SessionHydrationResult {
  const parsed = parseEnvelope(value)
  if (!parsed) return { kind: 'corrupt', message: '会话数据无法解析：未知 envelope' }

  const seen = new Set<string>()
  const turns = parsed.turns.map(normalizeTurn).filter((turn): turn is Turn => turn !== null)
  const normalized: Array<LegacySession & { agentId?: string }> = []
  for (const raw of parsed.sessions) {
    const session = normalizeLegacySession(raw, profiles)
    if (!session || seen.has(session.id)) continue
    seen.add(session.id)
    const rawRecord = raw as Record<string, unknown>
    const agentId = text(rawRecord.agentId).trim() || undefined
    normalized.push({ ...session, agentId })
  }

  const resolver = buildOwnerResolver(normalized, hints ?? { activeSessionByAgent: {} })
  const resolved: Session[] = []
  const unresolved: LegacySession[] = []
  for (const session of normalized) {
    if (session.agentId) {
      resolved.push({ ...session, agentId: session.agentId, metadata: session.metadata ?? {}, context: session.context ?? {} })
    } else {
      const owner = resolver(session)
      if (owner) resolved.push({ ...session, agentId: owner, metadata: session.metadata ?? {}, context: session.context ?? {} })
      else {
        const { agentId: _agentId, ...legacy } = session
        unresolved.push(legacy)
      }
    }
  }

  const withTurns = turns.length > 0 ? { turns } : {}
  if (unresolved.length > 0) return { kind: 'needs-owner-resolution', sessions: resolved, unresolved, ...withTurns }
  return { kind: 'ready', sessions: resolved, ...withTurns }
}

function parseStoredSessions(raw: string | null, profiles: PersistedProfile[], hints: OwnerHints): SessionHydrationResult | null {
  if (!raw) return null
  try {
    const parsed: unknown = JSON.parse(raw)
    return parseEnvelope(parsed) ? normalizeSessions(parsed, profiles, hints) : { kind: 'corrupt', message: '会话数据损坏：未知 envelope' }
  } catch {
    // 可忽略 error 对象本身：JSON.parse 只会抛 SyntaxError，损坏输入无法修复，
    // 细节无消费方——归一为 corrupt 结果上抛即为完整故障上报，不留静默丢错。
    return { kind: 'corrupt', message: '会话数据损坏：JSON 解析失败' }
  }
}

export function serializeSessions(sessions: Array<PersistedSession | LegacySession>, turns: Turn[] = []): string {
  const envelope: SessionEnvelope = { version: SESSION_SCHEMA_VERSION, sessions, ...(turns.length > 0 ? { turns } : {}) }
  return JSON.stringify(envelope)
}

export function parseSessions(raw: string | null, profiles: PersistedProfile[], hints?: OwnerHints): SessionHydrationResult {
  return parseStoredSessions(raw, profiles, hints ?? { activeSessionByAgent: {} }) ?? { kind: 'ready', sessions: [] }
}

// The snapshot is the atomic generation pointer. Keeping its discriminator first lets
// a row write read the current generation without parsing or serializing the base.
const snapshotPrefix = '{"snapshotId":"'
const rowPrefix = 'pylon-session-row:v1:'
const legacyJournalKey = 'pylon-session-row-cache:v1'
const journalThreshold = 128
const localGeneration = new WeakMap<StorageLike, { generation: string; rowIds?: Set<string> }>()

type SnapshotStorage = Pick<StorageLike, 'getItem'> & Partial<Pick<Storage, 'key' | 'length'>>
type RowEdits = Array<[string, unknown?]>

function generationOf(raw: string | null): string | null {
  if (!raw?.startsWith(snapshotPrefix)) return null
  const end = snapshotPrefix.length + 36 // crypto.randomUUID()
  return raw[end] === '"' ? raw.slice(snapshotPrefix.length, end) : null
}

function rowKey(generation: string, id: string): string {
  return rowPrefix + generation + ':' + id
}

function storedKeys(storage: SnapshotStorage): string[] | undefined {
  if (!storage.key || typeof storage.length !== 'number') return undefined
  const keys: string[] = []
  for (let i = 0, n = storage.length; i < n; i++) {
    const key = storage.key(i)
    if (key?.startsWith(rowPrefix)) keys.push(key)
  }
  return keys
}

function parseEdits(raw: string): RowEdits {
  const edits: unknown = JSON.parse(raw)
  if (!Array.isArray(edits) || !edits.every(pair => Array.isArray(pair) && (pair.length === 1 || pair.length === 2) && typeof pair[0] === 'string')) {
    throw new Error('会话行缓存损坏')
  }
  return edits as RowEdits
}

export function readSessionSnapshot(storage: SnapshotStorage): string | null {
  const raw = storage.getItem(SESSION_STORAGE_KEY)
  if (!raw) return raw
  const generation = generationOf(raw)
  const oldJournal = storage.getItem(legacyJournalKey)
  if (!generation && !oldJournal) return raw
  const prefix = rowPrefix + generation + ':'
  const keys = generation ? storedKeys(storage)?.filter(key => key.startsWith(prefix)) : undefined
  if (keys?.length === 0) return raw
  const envelope = JSON.parse(raw)
  if (!envelope?.snapshotId || !Array.isArray(envelope.sessions)) return raw

  if (!generation) {
    const journal = JSON.parse(oldJournal!)
    if (envelope.snapshotId !== journal?.snapshotId || !Array.isArray(journal.rows)) return raw
    const replaced = new Map<string, Session>(journal.rows.map((row: Session) => [row.id, row]))
    return JSON.stringify({ ...envelope, sessions: envelope.sessions.map((row: Session) => replaced.get(row.id) ?? row) })
  }
  const changes = new Map<string, Record<string, unknown>>()
  for (const key of keys ?? envelope.sessions.map((row: Session) => rowKey(generation, row.id))) {
    const edits = storage.getItem(key)
    if (edits !== null) changes.set(key.slice(prefix.length), Object.fromEntries(parseEdits(edits)))
  }
  if (!changes.size) return raw
  return JSON.stringify({ ...envelope, sessions: envelope.sessions.map((row: Session) => {
    const edits = changes.get(row.id)
    return edits ? { ...row, ...edits } : row
  }) })
}

function persistSnapshot(storage: StorageLike, sessions: Array<PersistedSession | LegacySession>, turns: Turn[]): boolean {
  try {
    // Collect garbage before publishing a new generation. Never remove a key from a
    // generation created concurrently after publication.
    const oldKeys = storedKeys(storage)
    const previous = oldKeys ? null : storage.getItem(SESSION_STORAGE_KEY)
    const previousId = generationOf(previous)
    const obsolete = oldKeys ?? (previousId
      ? JSON.parse(previous!).sessions.map((row: Session) => rowKey(previousId, row.id)) as string[] : [])
    const snapshotId = sessions.length >= journalThreshold ? globalThis.crypto?.randomUUID?.() : undefined
    storage.setItem(SESSION_STORAGE_KEY, JSON.stringify({
      ...(snapshotId ? { snapshotId } : {}), version: SESSION_SCHEMA_VERSION, sessions, ...(turns.length ? { turns } : {}),
    }))
    if (snapshotId) localGeneration.set(storage, { generation: snapshotId })
    else localGeneration.delete(storage)
    for (const key of obsolete) storage.removeItem(key)
    if (storage.getItem(legacyJournalKey) !== null) storage.removeItem(legacyJournalKey)
    return true
  } catch {
    return false
  }
}

// Only the caller's changed fields cross a window boundary. A missing base can be
// initialized from memory; a missing row in an existing base must never be resurrected.
export function persistChangedSession(storage: StorageLike, id: string, patch: Partial<Session>, initialize: () => boolean): boolean {
  try {
    for (let attempt = 0; attempt < 2; attempt++) {
      const raw = storage.getItem(SESSION_STORAGE_KEY)
      if (raw === null) return initialize()
      const generation = generationOf(raw)
      if (generation) {
        let known = localGeneration.get(storage)
        if (known?.generation !== generation) {
          const rows: Session[] = JSON.parse(raw).sessions
          known = { generation, rowIds: new Set(rows.map(row => row.id)) }
          localGeneration.set(storage, known)
        }
        if (known.rowIds && !known.rowIds.has(id)) return false
        const key = rowKey(generation, id)
        const prior = storage.getItem(key)
        const edits = { ...(prior ? Object.fromEntries(parseEdits(prior)) : {}), ...patch }
        // A one-element entry clears an optional field after JSON round-trip.
        storage.setItem(key, JSON.stringify(Object.entries(edits).map(([field, value]) => value === undefined ? [field] : [field, value])))
        // A different window may publish a new base between our generation read
        // and this write. Reapply the same fields to that generation once.
        if (generationOf(storage.getItem(SESSION_STORAGE_KEY)) === generation) return true
        continue
      }
      // Small and legacy mirrors update the latest durable row, including unrelated
      // metadata, unresolved sessions, and turns that this window may not have seen.
      const durable = JSON.parse(readSessionSnapshot(storage)!)
      const envelope = parseEnvelope(durable)
      if (!envelope) return false
      const sessions = envelope.sessions as Array<PersistedSession | LegacySession>
      const index = sessions.findIndex(row => row.id === id)
      if (index < 0) return false
      sessions[index] = { ...sessions[index], ...patch }
      return persistSnapshot(storage, sessions, envelope.turns as Turn[])
    }
    return false
  } catch {
    return false
  }
}

export function persistSessions(storage: StorageLike, sessions: PersistedSession[], turns: Turn[] = []): boolean {
  return persistSnapshot(storage, sessions, turns)
}

/**
 * CR-001：mutation 持久化保留 unresolved 现场——把尚未定 owner 的 legacy 会话
 * （原样、不补 agentId）与已解析会话并入同一 v2 envelope 写盘，避免用 resolved 子集
 * 覆盖存储而永久丢失未决数据。下次 loadSessions 重新推断/归类（幂等，无副作用）。
 */
export function persistSessionsWithUnresolved(
  storage: StorageLike,
  sessions: PersistedSession[],
  unresolved: readonly LegacySession[],
  turns: Turn[] = [],
): boolean {
  return persistSnapshot(storage, unresolved.length ? [...sessions, ...unresolved] : sessions, turns)
}

/**
 * 加载会话并迁移：
 * - ready：迁移写回 v2（含推断出的 agentId）；
 * - needs-owner-resolution：不写回——保留原始数据，等待恢复选择流程显式定 owner；
 * - corrupt：不写回，保留现场供诊断。
 */
export function loadSessions(storage: StorageLike, profiles: PersistedProfile[], hints?: OwnerHints): SessionHydrationResult {
  localGeneration.delete(storage)
  const ownerHints = hints ?? { activeSessionByAgent: {} }
  let current: SessionHydrationResult | null
  try {
    current = parseStoredSessions(readSessionSnapshot(storage), profiles, ownerHints)
  } catch {
    current = { kind: 'corrupt', message: '会话缓存无法解析' }
  }
  // 新 key 有可用数据（ready / needs-owner-resolution）时以它为准；损坏结果不视为权威
  if (current && current.kind !== 'corrupt') {
    if (current.kind === 'ready' && current.sessions.length > 0) persistSessions(storage, current.sessions, current.turns ?? [])
    return current
  }

  // 新 key 缺失或损坏：回退旧 key 迁移（旧 key 也 ready 时迁移结果覆盖已损坏数据，
  // 否则保留现场等待恢复选择/诊断）
  const legacyRaw = storage.getItem(LEGACY_SESSION_STORAGE_KEY)
  const legacy = parseStoredSessions(legacyRaw, profiles, ownerHints)
  if (!legacy) return current ?? { kind: 'ready', sessions: [] }
  if (legacy.kind === 'ready') {
    if (persistSessions(storage, legacy.sessions, legacy.turns ?? [])) storage.removeItem(LEGACY_SESSION_STORAGE_KEY)
  }
  return legacy
}
