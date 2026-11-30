export type PluginResourceDisposable = (() => void | Promise<void>) | {
  dispose: () => void | Promise<void>
}

export interface PluginResourceMetadata {
  readonly resourceId?: string
  readonly label?: string
}

export interface PluginCleanupError {
  readonly resourceId: string
  readonly message: string
}

export interface PluginScopeDisposeResult {
  readonly disposed: number
  readonly remaining: number
  readonly errors: readonly PluginCleanupError[]
}

interface PluginResourceRecord {
  readonly resourceId: string
  readonly label?: string
  readonly dispose: () => void | Promise<void>
}

function normalizeDisposable(resource: PluginResourceDisposable): () => void | Promise<void> {
  return typeof resource === 'function' ? resource : () => resource.dispose()
}

function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

// A plugin may keep the returned unsubscribe after calling it. Clear its
// captured cleanup so this handle then retains neither the listener nor its target.
function releaseOnce(cleanup: (() => void) | undefined): () => void {
  return () => {
    if (!cleanup) return
    cleanup()
    cleanup = undefined
  }
}

export class PluginScope {
  readonly ownerKey: string
  private resources = new Map<string, PluginResourceRecord>()
  private closing = false
  private disposed = false
  private resourceSequence = 0
  private disposal: Promise<PluginScopeDisposeResult> | undefined

  constructor(ownerKey: string) {
    if (!ownerKey) throw new Error('PluginScope ownerKey 不能为空')
    this.ownerKey = ownerKey
  }

  get isDisposed(): boolean {
    return this.disposed
  }

  get size(): number {
    return this.resources.size
  }

  add<T extends PluginResourceDisposable>(resource: T, metadata: PluginResourceMetadata = {}): T {
    this.register(normalizeDisposable(resource), metadata)
    return resource
  }

  private register(dispose: PluginResourceRecord['dispose'], metadata: PluginResourceMetadata): string {
    this.assertOpen()
    let resourceId = metadata.resourceId
    if (resourceId === undefined) {
      do { resourceId = `${this.ownerKey}:resource-${++this.resourceSequence}` }
      while (this.resources.has(resourceId))
    }
    if (this.resources.has(resourceId)) {
      throw new Error(`PluginScope resourceId 重复：${resourceId}`)
    }
    this.resources.set(resourceId, { resourceId, label: metadata.label, dispose })
    return resourceId
  }

  trackUnsubscribe(unsubscribe: () => void, metadata: PluginResourceMetadata = {}): () => void {
    const remove = releaseOnce(() => {
      unsubscribe()
      this.resources.delete(resourceId)
    })
    let resourceId: string
    try {
      resourceId = this.register(remove, metadata)
    } catch (error) {
      unsubscribe()
      throw error
    }
    return remove
  }

  listen(
    target: EventTarget,
    type: string,
    listener: EventListenerOrEventListenerObject,
    options?: boolean | AddEventListenerOptions,
  ): () => void {
    this.assertOpen()
    target.addEventListener(type, listener, options)
    return this.trackUnsubscribe(() => target.removeEventListener(type, listener, options), { label: `event:${type}` })
  }

  setTimeout(handler: TimerHandler, timeout?: number, ...args: unknown[]): ReturnType<typeof setTimeout> {
    this.assertOpen()
    let cleanupTimer: ReturnType<typeof globalThis.setTimeout> | undefined
    const forget = () => this.resources.delete(resourceId)
    // Keep native string/TrustedScript handling and CSP checks in the host.
    const callback = typeof handler === 'function'
      ? function (this: unknown, ...values: unknown[]) {
          forget()
          return Reflect.apply(handler, this, values)
        }
      : handler
    const handle = globalThis.setTimeout(callback, timeout, ...args)
    const resourceId = this.register(() => {
      globalThis.clearTimeout(handle)
      if (cleanupTimer !== undefined) globalThis.clearTimeout(cleanupTimer)
    }, { label: 'timeout' })
    if (typeof handler !== 'function') {
      cleanupTimer = globalThis.setTimeout(forget, timeout)
    }
    // DOM lib 返回 number、node 类型环境（vite 的 @types/node peer）返回 Timeout：
    // 桥接两种,避免 TS2322 在 fresh install（CI）与本地（无 node 类型）之间摇摆。
    return handle as unknown as ReturnType<typeof setTimeout>
  }

  setInterval(handler: TimerHandler, timeout?: number, ...args: unknown[]): ReturnType<typeof setInterval> {
    this.assertOpen()
    const handle = globalThis.setInterval(handler, timeout, ...args)
    this.add(() => globalThis.clearInterval(handle), { label: 'interval' })
    return handle as unknown as ReturnType<typeof setInterval>
  }

  createAbortController(): AbortController {
    this.assertOpen()
    const controller = new AbortController()
    this.add(
      () => controller.abort(`PluginScope disposed: ${this.ownerKey}`),
      { label: 'abort-controller' },
    )
    return controller
  }

  disposeNow(): Promise<PluginScopeDisposeResult> {
    return this.dispose()
  }

  dispose(): Promise<PluginScopeDisposeResult> {
    if (this.disposal) return this.disposal
    this.closing = true
    const operation = this.performDispose()
    this.disposal = operation
    void operation.finally(() => {
      if (this.disposal === operation) this.disposal = undefined
    })
    return operation
  }

  private assertOpen(): void {
    if (this.closing) throw new Error(`PluginScope 已释放：${this.ownerKey}`)
  }

  private async performDispose(): Promise<PluginScopeDisposeResult> {
    let disposed = 0
    const errors: PluginCleanupError[] = []
    for (const record of [...this.resources.values()].reverse()) {
      if (!this.resources.has(record.resourceId)) continue
      try {
        await record.dispose()
        this.resources.delete(record.resourceId)
        disposed += 1
      } catch (error) {
        errors.push(Object.freeze({
          resourceId: record.resourceId,
          message: messageOf(error),
        }))
      }
    }
    this.disposed = this.resources.size === 0
    return Object.freeze({
      disposed,
      remaining: this.resources.size,
      errors: Object.freeze(errors),
    })
  }
}
