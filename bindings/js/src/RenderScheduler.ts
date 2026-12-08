/**
 * The order the worker draws tiles in, and which ones it stops waiting to draw.
 *
 * A pinch passes through several zooms, and the map asks for the tiles of each
 * one on the way. Started as they arrived, every one of them fetches its
 * sources and is drawn, one after another on the worker's single thread, ahead
 * of the zoom the pinch ended on -- and most of them the map has already given
 * up on (on a Pixel 5a, 106 of 182 requests after seven pinches). The host
 * cannot always say so: Chromium does not abort a service worker's request
 * when the page aborts the fetch, so the cancel never reaches here.
 *
 * So the map's own requests say it instead. The zoom asked for last, per lane
 * (the ground and the labels are drawn at different zooms), is the one on
 * screen:
 *
 * - at most {@link RenderSchedulerOptions.concurrency} tiles are under way at
 *   once, and the rest wait;
 * - a waiting tile at the current zoom goes first, the newest first;
 * - a tile still waiting {@link RenderSchedulerOptions.staleAfterMs} after a
 *   newer zoom was asked for is given up with {@link SupersededError}. That
 *   is a failure, not an empty tile, so a map that does still want it asks
 *   again -- and the request that does is then the newest.
 *
 * android-sdk-core's and ios-sdk-core's tile servers get the same effect from
 * the map's own cancellation (`isCancelled`), which the web does not have.
 */

export interface RenderSchedulerOptions {
    /**
     * Tiles under way at once. Drawing is on one thread either way; this caps
     * how many source fetches run alongside it. 6 is what a browser keeps open
     * to one host over HTTP/1.1.
     */
    concurrency?: number;
    /**
     * How long a tile of an earlier zoom may wait once a newer zoom is asked
     * for. Not zero: a map can ask for two zooms together (a parent as a
     * placeholder, a pan across a level boundary), and those are not stale.
     */
    staleAfterMs?: number;
    /** Clock, for tests. */
    now?: () => number;
}

/** A tile given up because the map has moved on to another zoom. */
export class SupersededError extends Error {
    constructor(z: number, current: number) {
        super(`tile at zoom ${z} superseded by zoom ${current}`);
        this.name = 'SupersededError';
    }
}

interface Waiting {
    readonly lane: string;
    readonly z: number;
    readonly seq: number;
    readonly enqueuedAt: number;
    readonly signal: AbortSignal | undefined;
    readonly start: () => void;
    readonly fail: (error: Error) => void;
    readonly onAbort: () => void;
}

export class RenderScheduler {
    private readonly concurrency: number;
    private readonly staleAfterMs: number;
    private readonly now: () => number;
    private readonly waiting: Waiting[] = [];
    /** Per lane: the zoom asked for last, and since when. */
    private readonly current = new Map<string, { z: number; since: number }>();
    private active = 0;
    private seq = 0;
    private sweepTimer: ReturnType<typeof setTimeout> | null = null;

    constructor(options: RenderSchedulerOptions = {}) {
        this.concurrency = Math.max(1, options.concurrency ?? 6);
        this.staleAfterMs = Math.max(0, options.staleAfterMs ?? 1000);
        this.now = options.now ?? (() => performance.now());
    }

    /** Tiles waiting for a turn. */
    get pending(): number {
        return this.waiting.length;
    }

    /** Tiles under way. */
    get running(): number {
        return this.active;
    }

    /**
     * Runs `task` when its turn comes. Rejects with {@link SupersededError}
     * if it is given up first, or with an `AbortError` if `signal` fires
     * while it waits; once started, the task watches `signal` itself.
     */
    run<T>(lane: string, z: number, signal: AbortSignal | undefined, task: () => Promise<T>): Promise<T> {
        const at = this.now();
        const latest = this.current.get(lane);
        if (!latest || latest.z !== z) this.current.set(lane, { z, since: at });

        return new Promise<T>((resolve, reject) => {
            if (signal?.aborted) {
                reject(abortError());
                return;
            }
            const entry: Waiting = {
                lane,
                z,
                seq: ++this.seq,
                enqueuedAt: at,
                signal,
                start: () => {
                    this.active++;
                    let result: Promise<T>;
                    try {
                        result = task();
                    } catch (error) {
                        result = Promise.reject(error);
                    }
                    result.then(resolve, reject).finally(() => {
                        this.active--;
                        this.pump();
                    });
                },
                fail: reject,
                onAbort: () => {
                    if (this.remove(entry)) reject(abortError());
                },
            };
            signal?.addEventListener('abort', entry.onAbort, { once: true });
            this.waiting.push(entry);
            this.pump();
        });
    }

    private remove(entry: Waiting): boolean {
        const index = this.waiting.indexOf(entry);
        if (index < 0) return false;
        this.waiting.splice(index, 1);
        entry.signal?.removeEventListener('abort', entry.onAbort);
        return true;
    }

    /** Gives up the waiting tiles a newer zoom has left behind. */
    private sweep(): void {
        const now = this.now();
        for (const entry of [...this.waiting]) {
            const latest = this.current.get(entry.lane);
            if (!latest || latest.z === entry.z) continue;
            // Asked for after the zoom changed: the map wants both.
            if (latest.since <= entry.enqueuedAt) continue;
            if (now - Math.max(entry.enqueuedAt, latest.since) < this.staleAfterMs) continue;
            this.remove(entry);
            entry.fail(new SupersededError(entry.z, latest.z));
        }
    }

    private next(): Waiting | undefined {
        let best: Waiting | undefined;
        let bestCurrent = false;
        for (const entry of this.waiting) {
            const isCurrent = this.current.get(entry.lane)?.z === entry.z;
            if (
                !best ||
                (isCurrent && !bestCurrent) ||
                (isCurrent === bestCurrent && entry.seq > best.seq)
            ) {
                best = entry;
                bestCurrent = isCurrent;
            }
        }
        return best;
    }

    private pump(): void {
        this.sweep();
        while (this.active < this.concurrency) {
            const entry = this.next();
            if (!entry) break;
            this.remove(entry);
            entry.start();
        }
        this.scheduleSweep();
    }

    /**
     * Waiting tiles are given up on time, not only when a slot frees: a tile
     * left waiting holds the page's answer, and the service worker's, until
     * it is drawn or given up.
     */
    private scheduleSweep(): void {
        if (this.sweepTimer !== null || this.waiting.length === 0) return;
        this.sweepTimer = setTimeout(() => {
            this.sweepTimer = null;
            this.pump();
        }, Math.max(50, this.staleAfterMs / 2));
    }
}

function abortError(): Error {
    const error = new Error('The tile was no longer wanted');
    error.name = 'AbortError';
    return error;
}
