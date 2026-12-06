import type { PMTiles } from 'pmtiles';
import { digest } from './RenderedTileCache';

/** What a style source says about where its tiles are. */
interface StyleSource {
    type?: unknown;
    url?: unknown;
    tiles?: unknown;
    minzoom?: unknown;
    maxzoom?: unknown;
    bounds?: unknown;
}

/** The archive's header, as much of it as a style needs. */
export interface PMTilesSourceHeader {
    readonly tileType: number;
    readonly minZoom: number;
    readonly maxZoom: number;
    readonly minLon: number;
    readonly minLat: number;
    readonly maxLon: number;
    readonly maxLat: number;
}

/** `TileType.Mvt` in the `pmtiles` package. */
const TILE_TYPE_MVT = 1;

const TILE_TYPE_NAMES: Record<number, string> = {
    0: 'unknown',
    1: 'MVT',
    2: 'PNG',
    3: 'JPEG',
    4: 'WebP',
    5: 'AVIF',
    6: 'MLT',
};

/**
 * The PMTiles archives a style reads from, and the style rewritten to name
 * their tiles.
 *
 * A style says `"url": "pmtiles://https://…/file.pmtiles"` -- the form
 * MapLibre uses -- or puts `pmtiles://<archive>/{z}/{x}/{y}` in `tiles`.
 * Neither the renderer here nor every map that draws a style itself knows
 * that scheme: they ask for tiles by URL. So each such source is opened here,
 * its zoom range and bounds are copied from the archive's header, and its
 * tiles become a template this class answers -- an internal scheme for the
 * renderer ({@link rewrite}), or whatever the caller serves them under for a
 * map ({@link rewriteServedBy}, answered by {@link servedTile}).
 *
 * The archives are read with the `pmtiles` package, a range at a time, so a
 * remote archive can be any size; the server has to support HTTP `Range`.
 * It is loaded only when a style names an archive.
 *
 * Archives are kept by location, so a restyle that names the same file reads
 * it with the directories already loaded. A location becomes a short token
 * in URLs, which keeps slashes and colons out of paths.
 *
 * android-vectortile's `PMTilesSources` is the same class.
 */
export class PMTilesSources {
    /** What a style names an archive with. */
    static readonly SCHEME = 'pmtiles://';
    /** What {@link rewrite} names the archive's tiles with. */
    private static readonly INTERNAL_SCHEME = 'mcpmtiles://';

    private readonly archives = new Map<string, Promise<PMTiles>>();
    private readonly locations = new Map<string, string>();

    constructor(private readonly headers: Record<string, string> = {}) {}

    /** Whether `styleText` may name an archive; cheap, and may say yes wrongly. */
    static mayName(style: string | object): boolean {
        const text = typeof style === 'string' ? style : JSON.stringify(style);
        return text.includes(PMTilesSources.SCHEME);
    }

    /**
     * Where the archive of a vector `source` is, or null when it is not read
     * from one.
     */
    static locationOf(source: StyleSource): string | null {
        const scheme = PMTilesSources.SCHEME;
        if (typeof source.url === 'string' && source.url.startsWith(scheme)) {
            return source.url.slice(scheme.length);
        }
        if (!Array.isArray(source.tiles) || source.tiles.length !== 1) return null;
        const template = source.tiles[0];
        if (typeof template !== 'string' || !template.startsWith(scheme)) return null;
        return template
            .slice(scheme.length)
            .replace(/\.(mvt|pbf)$/, '')
            .replace(/\/\{z\}\/\{x\}\/\{y\}$/, '');
    }

    /**
     * `styleText` with its PMTiles sources read by {@link tile}. Opens the
     * archives not yet open, which reads their headers. The style comes back
     * unchanged when it names no archive.
     *
     * @throws when an archive cannot be opened, or holds something other
     *   than vector tiles
     */
    rewrite(styleText: string): Promise<string> {
        return this.rewriteWith(styleText, (token) => `${PMTilesSources.INTERNAL_SCHEME}${token}/{z}/{x}/{y}`);
    }

    /**
     * `style` with its PMTiles sources' tiles at `template(token)`, for a map
     * that draws the style itself. The template names `{z}`, `{x}` and `{y}`;
     * whatever serves it answers with {@link servedTile}.
     */
    rewriteServedBy(style: string | object, template: (token: string) => string): Promise<string> {
        const text = typeof style === 'string' ? style : JSON.stringify(style);
        return this.rewriteWith(text, template);
    }

    private async rewriteWith(styleText: string, template: (token: string) => string): Promise<string> {
        if (!styleText.includes(PMTilesSources.SCHEME)) return styleText;
        const style = JSON.parse(styleText) as { sources?: Record<string, StyleSource> };
        const sources = style.sources;
        if (!sources || typeof sources !== 'object') return styleText;
        let changed = false;
        for (const [id, source] of Object.entries(sources)) {
            if (!source || typeof source !== 'object' || source.type !== 'vector') continue;
            const location = PMTilesSources.locationOf(source);
            if (location === null) continue;
            const token = this.tokenOf(location);
            const header = await this.header(token);
            if (header.tileType !== TILE_TYPE_MVT) {
                const kind = TILE_TYPE_NAMES[header.tileType] ?? `type ${header.tileType}`;
                throw new Error(`source "${id}" is a ${kind} archive; a vector source needs MVT tiles`);
            }
            delete source.url;
            source.tiles = [template(token)];
            // The style's own range wins: it may stop short of the archive on
            // purpose. Without one, the archive says what it has, and beyond
            // its deepest zoom its deepest tiles are over-zoomed.
            if (source.minzoom === undefined) source.minzoom = header.minZoom;
            if (source.maxzoom === undefined) source.maxzoom = header.maxZoom;
            if (source.bounds === undefined) {
                source.bounds = [header.minLon, header.minLat, header.maxLon, header.maxLat];
            }
            changed = true;
        }
        return changed ? JSON.stringify(style) : styleText;
    }

    /** Whether `url` is one of the tiles {@link rewrite} made. */
    owns(url: string): boolean {
        return url.startsWith(PMTilesSources.INTERNAL_SCHEME);
    }

    /**
     * The tile `url` names, decompressed; null when the archive has none.
     *
     * @throws when it cannot be read now
     */
    tile(url: string, signal?: AbortSignal): Promise<Uint8Array | null> {
        const [token, z, x, y, ...rest] = url.slice(PMTilesSources.INTERNAL_SCHEME.length).split('/');
        if (token === undefined || y === undefined || rest.length > 0) {
            return Promise.reject(new Error(`not a PMTiles tile: ${url}`));
        }
        return this.servedTile(token, Number(z), Number(x), Number(y), signal);
    }

    /**
     * The tile at `z`/`x`/`y` of the archive `token` names -- the token a
     * template given to {@link rewriteServedBy} was called with --
     * decompressed; null when the archive has none there.
     *
     * @throws when it cannot be read now, or the token names no archive
     */
    async servedTile(
        token: string,
        z: number,
        x: number,
        y: number,
        signal?: AbortSignal,
    ): Promise<Uint8Array | null> {
        if (![z, x, y].every(Number.isInteger) || z < 0 || z > 26) return null;
        const n = 2 ** z;
        if (x < 0 || y < 0 || x >= n || y >= n) return null;
        const opening = this.open(token);
        const archive = await opening;
        try {
            const response = await archive.getZxy(z, x, y, signal);
            if (!response || response.data.byteLength === 0) return null;
            return new Uint8Array(response.data);
        } catch (error) {
            // The reader keeps a directory read that failed, so every tile
            // under it would fail the same way. Open the archive afresh next
            // time; a cancelled read is not a failure of the archive.
            if ((error as { name?: string } | null)?.name !== 'AbortError' && this.archives.get(token) === opening) {
                this.archives.delete(token);
            }
            throw error;
        }
    }

    /** The header of the archive `token` names. */
    async header(token: string): Promise<PMTilesSourceHeader> {
        const archive = await this.open(token);
        return archive.getHeader();
    }

    /** Forgets every archive. Reads in flight finish; nothing is reused. */
    close(): void {
        this.archives.clear();
    }

    private tokenOf(location: string): string {
        // Two 32-bit digests rather than SHA-256: `crypto.subtle` is missing
        // outside secure contexts, and this only has to tell a style's
        // archives apart.
        const token = digest(location) + digest('pmtiles', location);
        this.locations.set(token, location);
        return token;
    }

    private open(token: string): Promise<PMTiles> {
        const existing = this.archives.get(token);
        if (existing) return existing;
        const location = this.locations.get(token);
        if (location === undefined) return Promise.reject(new Error(`unknown PMTiles archive ${token}`));
        const opening = (async () => {
            const { PMTiles, FetchSource } = await import('pmtiles');
            const archive = new PMTiles(new FetchSource(location, new Headers(this.headers)));
            // Reads the header and the root directory, so a location that is
            // not an archive fails here rather than on the first tile.
            await archive.getHeader();
            return archive;
        })();
        this.archives.set(token, opening);
        // A failed open is not kept: the next request tries again.
        opening.catch(() => {
            if (this.archives.get(token) === opening) this.archives.delete(token);
        });
        return opening;
    }
}
