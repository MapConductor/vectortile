/**
 * The worker's render order: the zoom asked for last goes first, newest
 * first, and tiles a newer zoom has left waiting are given up as failures.
 */
import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import { RenderScheduler, SupersededError } from '../dist/index.js';

/** A task that finishes when told to, recording when it started. */
function gate(log, name) {
    let open;
    const done = new Promise((resolve) => {
        open = resolve;
    });
    return {
        task: () => {
            log.push(name);
            return done.then(() => name);
        },
        open: () => open(),
    };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

describe('RenderScheduler', () => {
    it('runs no more than its concurrency at once', async () => {
        const log = [];
        const scheduler = new RenderScheduler({ concurrency: 2 });
        const gates = ['a', 'b', 'c'].map((name) => gate(log, name));
        const runs = gates.map((g) => scheduler.run('ground', 15, undefined, g.task));
        assert.equal(scheduler.running, 2);
        assert.equal(scheduler.pending, 1);
        gates.forEach((g) => g.open());
        assert.deepEqual(await Promise.all(runs), ['a', 'b', 'c']);
        assert.equal(scheduler.running, 0);
    });

    it('draws the current zoom first, newest first', async () => {
        const log = [];
        let now = 0;
        const scheduler = new RenderScheduler({ concurrency: 1, staleAfterMs: 10_000, now: () => now });
        const blocker = gate(log, 'blocker');
        const first = scheduler.run('ground', 14, undefined, blocker.task);
        const gates = {};
        const runs = [];
        for (const [name, z] of [['z15a', 15], ['z15b', 15], ['z16a', 16], ['z16b', 16]]) {
            now += 1;
            gates[name] = gate(log, name);
            runs.push(scheduler.run('ground', z, undefined, gates[name].task));
        }
        blocker.open();
        await first;
        for (const name of ['z16b', 'z16a', 'z15b', 'z15a']) {
            await tick();
            assert.equal(log.at(-1), name);
            gates[name].open();
        }
        await Promise.all(runs);
    });

    it('gives up tiles a newer zoom left waiting, as failures', async () => {
        const log = [];
        let now = 0;
        const scheduler = new RenderScheduler({ concurrency: 1, staleAfterMs: 1000, now: () => now });
        const blocker = gate(log, 'blocker');
        const first = scheduler.run('ground', 15, undefined, blocker.task);
        const stale = scheduler.run('ground', 15, undefined, gate(log, 'stale').task);
        now = 100;
        const fresh = gate(log, 'fresh');
        const current = scheduler.run('ground', 16, undefined, fresh.task);
        // Not yet: the map may want both zooms for a moment.
        now = 900;
        blocker.open();
        await first;
        await tick();
        assert.equal(log.at(-1), 'fresh');
        now = 1200;
        fresh.open();
        await current;
        await assert.rejects(stale, SupersededError);
        assert.ok(!log.includes('stale'));
    });

    it('keeps a tile of the earlier zoom asked for again after the change', async () => {
        const log = [];
        let now = 0;
        const scheduler = new RenderScheduler({ concurrency: 1, staleAfterMs: 100, now: () => now });
        const blocker = gate(log, 'blocker');
        const first = scheduler.run('ground', 16, undefined, blocker.task);
        now = 10;
        const back = gate(log, 'back');
        // The pinch came back to 15: the request is newer than the zoom change.
        const run = scheduler.run('ground', 15, undefined, back.task);
        now = 1000;
        blocker.open();
        await first;
        await tick();
        assert.equal(log.at(-1), 'back');
        back.open();
        assert.equal(await run, 'back');
    });

    it('keeps lanes apart: the labels at another zoom are not stale', async () => {
        const log = [];
        let now = 0;
        const scheduler = new RenderScheduler({ concurrency: 1, staleAfterMs: 100, now: () => now });
        const blocker = gate(log, 'blocker');
        const first = scheduler.run('ground', 16, undefined, blocker.task);
        const labels = gate(log, 'labels');
        const run = scheduler.run('labels', 18, undefined, labels.task);
        now = 1000;
        blocker.open();
        await first;
        await tick();
        labels.open();
        assert.equal(await run, 'labels');
    });

    it('gives up stale tiles on time, with no slot freeing', async () => {
        const log = [];
        let now = 0;
        const scheduler = new RenderScheduler({ concurrency: 1, staleAfterMs: 100, now: () => now });
        const blocker = gate(log, 'blocker');
        const first = scheduler.run('ground', 16, undefined, blocker.task);
        const stale = scheduler.run('ground', 16, undefined, gate(log, 'stale').task);
        now = 1;
        const freshGate = gate(log, 'fresh');
        const fresh = scheduler.run('ground', 17, undefined, freshGate.task);
        now = 500;
        // The sweep timer runs every staleAfterMs / 2 of real time.
        await assert.rejects(stale, SupersededError);
        blocker.open();
        await first;
        await tick();
        assert.equal(scheduler.pending, 0);
        freshGate.open();
        assert.equal(await fresh, 'fresh');
    });

    it('drops a waiting tile whose signal fires, without running it', async () => {
        const log = [];
        const scheduler = new RenderScheduler({ concurrency: 1 });
        const blocker = gate(log, 'blocker');
        const first = scheduler.run('ground', 15, undefined, blocker.task);
        const abort = new AbortController();
        const dropped = scheduler.run('ground', 15, abort.signal, gate(log, 'dropped').task);
        abort.abort();
        await assert.rejects(dropped, { name: 'AbortError' });
        assert.equal(scheduler.pending, 0);
        blocker.open();
        await first;
        assert.ok(!log.includes('dropped'));
    });
});
