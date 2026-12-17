// One cancellable reconnect timer with bounded exponential backoff.

export type Later = (callback: () => void, ms: number) => undefined | (() => void);

export class ReconnectTimer {
  private delay = 500;
  private queued = false;
  private stopped = false;
  private cancel: (() => void) | undefined;
  private readonly later: Later;

  constructor(later: Later) {
    this.later = later;
  }

  schedule(attempt: () => void): void {
    if (this.stopped || this.queued) return;
    this.queued = true;
    this.cancel =
      this.later(() => {
        this.queued = false;
        this.cancel = undefined;
        if (!this.stopped) attempt();
      }, this.delay) || undefined;
  }

  failed(): void {
    this.delay = Math.min(this.delay * 2, 10_000);
  }

  connected(): void {
    this.delay = 500;
  }

  stop(): void {
    this.stopped = true;
    this.cancel?.();
    this.cancel = undefined;
    this.queued = false;
  }
}
