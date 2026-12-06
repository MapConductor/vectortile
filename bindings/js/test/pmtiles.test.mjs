/**
 * PMTiles sources in a style: how a source names its archive, what the style
 * is rewritten to, and the tiles read back from the archive.
 *
 * The archive tests need one, which is not kept in this repo: point
 * PMTILES_FIXTURE at a vector `.pmtiles` file and PMTILES_EXPECTED at a list
 * of `z/x/y md5-of-the-decompressed-tile` lines for it. They are skipped
 * otherwise. The archive is served over HTTP from here, with `Range`, the way
 * the browser reads one.
 */
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { after, before, describe, it } from 'node:test';

import { PMTilesSources, TileCache } from '../dist/index.js';

describe('PMTilesSources.locationOf', () => {
    it('reads the MapLibre url form', () => {
        assert.equal(
            PMTilesSources.locationOf({ type: 'vector', url: 'pmtiles://https://example.com/a.pmtiles' }),
            'https://example.com/a.pmtiles',
        );
    });

    it('reads a tiles template, with or without an extension', () => {
        for (const template of [
            'pmtiles://https://example.com/a.pmtiles/{z}/{x}/{y}',
            'pmtiles://https://example.com/a.pmtiles/{z}/{x}/{y}.mvt',
            'pmtiles://https://example.com/a.pmtiles/{z}/{x}/{y}.pbf',
        ]) {
            assert.equal(PMTilesSources.locationOf({ tiles: [template] }), 'https://example.com/a.pmtiles');
        }
    });

    it('leaves ordinary sources alone', () => {
        assert.equal(PMTilesSources.locationOf({ url: 'https://example.com/tiles.json' }), null);
        assert.equal(PMTilesSources.locationOf({ tiles: ['https://example.com/{z}/{x}/{y}.pbf'] }), null);
        assert.equal(PMTilesSources.locationOf({ tiles: ['pmtiles://a', 'pmtiles://b'] }), null);
    });
});

describe('PMTilesSources.rewrite without an archive', () => {
    it('returns a style naming none unchanged, without reading anything', async () => {
        const style = JSON.stringify({ version: 8, sources: { a: { type: 'vector', url: 'https://x/y.json' } } });
        assert.equal(await new PMTilesSources().rewrite(style), style);
    });

    it('owns only the tiles it made', () => {
        const sources = new PMTilesSources();
        assert.equal(sources.owns('mcpmtiles://0123456789abcdef/1/2/3'), true);
        assert.equal(sources.owns('https://example.com/1/2/3.pbf'), false);
    });
});

describe('TileCache.persistable', () => {
    it('keeps the tiles it may out of the persistent store, and only those', async () => {
        const writes = [];
        const cache = new TileCache();
        cache.persistent = {
            async get() {
                return null;
            },
            async put(key) {
                writes.push(key);
            },
        };
        cache.persistable = (url) => !url.startsWith('mcpmtiles://');
        const bytes = new Uint8Array([1, 2, 3]);
        await cache.get('mcpmtiles://t/0/0/0', async () => bytes);
        await cache.get('https://example.com/0/0/0.pbf', async () => bytes);
        await new Promise((resolve) => setTimeout(resolve, 0));
        assert.deepEqual(writes, ['https://example.com/0/0/0.pbf']);
    });
});

const fixture = process.env.PMTILES_FIXTURE;
const expectedList = process.env.PMTILES_EXPECTED;

describe('PMTilesSources with an archive', { skip: !fixture || !expectedList }, () => {
    let archive;
    let server;
    let base;
    /** When set, the server ignores `Range` and sends the whole file. */
    let ignoreRange = false;

    before(async () => {
        archive = readFileSync(fixture);
        server = createServer((request, response) => {
            const range = /^bytes=(\d+)-(\d+)$/.exec(request.headers.range ?? '');
            if (!range || ignoreRange) {
                response.writeHead(200, { 'Content-Length': archive.length, ETag: '"fixture"' });
                response.end(archive);
                return;
            }
            const start = Number(range[1]);
            const end = Math.min(Number(range[2]), archive.length - 1);
            response.writeHead(206, {
                'Content-Range': `bytes ${start}-${end}/${archive.length}`,
                'Content-Length': end - start + 1,
                ETag: '"fixture"',
            });
            response.end(archive.subarray(start, end + 1));
        });
        await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
        base = `http://127.0.0.1:${server.address().port}`;
    });

    after(() => server?.close());

    it('rewrites the source to tiles it answers, with the header\'s range and bounds', async () => {
        const sources = new PMTilesSources();
        const style = JSON.stringify({
            version: 8,
            sources: {
                archive: { type: 'vector', url: `pmtiles://${base}/a.pmtiles` },
                capped: { type: 'vector', url: `pmtiles://${base}/a.pmtiles`, maxzoom: 3 },
            },
            layers: [],
        });
        const rewritten = JSON.parse(await sources.rewrite(style));
        const source = rewritten.sources.archive;
        assert.equal(source.url, undefined);
        assert.equal(source.tiles.length, 1);
        assert.match(source.tiles[0], /^mcpmtiles:\/\/[0-9a-f]{16}\/\{z\}\/\{x\}\/\{y\}$/);
        assert.equal(typeof source.minzoom, 'number');
        assert.equal(typeof source.maxzoom, 'number');
        assert.equal(source.bounds.length, 4);
        // The style's own range wins.
        assert.equal(rewritten.sources.capped.maxzoom, 3);
        // Both name the same archive, so they share its token.
        assert.equal(rewritten.sources.capped.tiles[0], source.tiles[0]);
    });

    it('serves the tiles under any template a map is given', async () => {
        const sources = new PMTilesSources();
        const style = { version: 8, sources: { a: { type: 'vector', url: `pmtiles://${base}/a.pmtiles` } }, layers: [] };
        const rewritten = JSON.parse(
            await sources.rewriteServedBy(style, (token) => `http://tiles/${token}/{z}/{x}/{y}.png`),
        );
        const token = /^http:\/\/tiles\/([0-9a-f]+)\//.exec(rewritten.sources.a.tiles[0])[1];
        const first = readFileSync(expectedList, 'utf8').split('\n')[0].split(' ');
        const [z, x, y] = first[0].split('/').map(Number);
        const bytes = await sources.servedTile(token, z, x, y);
        assert.equal(createHash('md5').update(bytes).digest('hex'), first[1]);
    });

    it('reads every tile the archive has, decompressed', async () => {
        const sources = new PMTilesSources();
        const style = JSON.stringify({ version: 8, sources: { a: { type: 'vector', url: `pmtiles://${base}/a.pmtiles` } } });
        const template = JSON.parse(await sources.rewrite(style)).sources.a.tiles[0];
        const lines = readFileSync(expectedList, 'utf8').split('\n').filter(Boolean);
        for (const line of lines) {
            const [zxy, md5] = line.split(' ');
            const [z, x, y] = zxy.split('/');
            const url = template.replace('{z}', z).replace('{x}', x).replace('{y}', y);
            const bytes = await sources.tile(url);
            assert.ok(bytes, `${zxy} is in the archive`);
            assert.equal(createHash('md5').update(bytes).digest('hex'), md5, zxy);
        }
    });

    it('answers null where the archive has no tile, and outside the world', async () => {
        const sources = new PMTilesSources();
        const style = JSON.stringify({ version: 8, sources: { a: { type: 'vector', url: `pmtiles://${base}/a.pmtiles` } } });
        const template = JSON.parse(await sources.rewrite(style)).sources.a.tiles[0];
        const token = template.slice('mcpmtiles://'.length).split('/')[0];
        const listed = new Set(readFileSync(expectedList, 'utf8').split('\n').map((line) => line.split(' ')[0]));
        const header = await sources.header(token);
        let missing = null;
        for (let x = 0; x < 2 ** header.maxZoom && !missing; x++) {
            if (!listed.has(`${header.maxZoom}/${x}/0`)) missing = [header.maxZoom, x, 0];
        }
        if (missing) assert.equal(await sources.servedTile(token, ...missing), null);
        assert.equal(await sources.servedTile(token, 1, 2, 0), null);
        assert.equal(await sources.servedTile(token, header.maxZoom + 1, 0, 0), null);
    });

    it('refuses a server that ignores Range rather than downloading the file', async () => {
        ignoreRange = true;
        try {
            const style = JSON.stringify({ version: 8, sources: { a: { type: 'vector', url: `pmtiles://${base}/b.pmtiles` } } });
            await assert.rejects(new PMTilesSources().rewrite(style));
        } finally {
            ignoreRange = false;
        }
    });
});
