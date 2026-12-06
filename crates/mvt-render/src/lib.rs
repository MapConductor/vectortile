//! A MapLibre-style vector tile rasteriser.
//!
//! Turns a `style.json` plus fetched `.pbf` vector tiles into raster tiles, so
//! that map backends which cannot render vector styles (Google Maps, MapKit,
//! HERE, Cesium, …) can display one through an ordinary raster layer.
//!
//! # Two-phase API
//!
//! Rendering is split so that **no network I/O happens inside this crate**:
//!
//! 1. [`Renderer::plan`] returns the source tile URLs a target tile needs.
//! 2. The host fetches them — reusing its own HTTP stack, auth headers, cache
//!    and proxy settings — and passes the bytes back positionally.
//! 3. [`Renderer::render`] rasterises and returns PNG bytes.
//!
//! That shape matters for the cross-platform bindings: it means the FFI
//! boundary is crossed twice per tile with plain byte arrays, and never in the
//! reverse direction. On Android in particular, a callback from a Rust thread
//! into the JVM would need `AttachCurrentThread`; this design has none.
//!
//! # Scope
//!
//! Draws `background`, `fill`, `line`, `circle` and `symbol` layers.
//!
//! Labels need glyphs, which the host fetches from the style's `glyphs` URL
//! and hands over as a [`text::GlyphStore`]; without one the symbol layers are
//! simply skipped and everything else still draws. Placement is per tile, so a
//! label near an edge is placed without knowing what its neighbour placed —
//! see [`symbol`]. Icons come from the style's sprite sheet, which the host
//! fetches from [`Renderer::sprite_urls`] and hands over as a pair; see
//! [`sprite`]. Point placement only -- text along a line is reported by
//! [`symbol::unsupported`] rather than drawn.
//!
//! [`Renderer::unsupported_layer_types`] reports layer types nothing here
//! draws at all: raster, hillshade, fill-extrusion.

// A host may request the nearest raster grid while its vector basemap uses
// the lower source level. Scope this override to each native call/thread.
thread_local! {
    static EXTRA_SOURCE_ZOOM_OFFSET: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

pub fn set_thread_source_zoom_offset(offset: u8) -> u8 {
    EXTRA_SOURCE_ZOOM_OFFSET.with(|current| current.replace(offset.min(8)))
}

mod clock;
pub mod color;
pub mod dash;
mod decode_cache;
mod memory_cache;
pub mod expr;
pub mod filter;
pub mod glyphs;
pub mod gzip;
pub mod mercator;
pub mod model;
pub mod mvt;
pub mod query;
pub mod raster;
mod seams;
pub mod sprite;
pub mod style;
pub mod symbol;
#[cfg(feature = "tessellate")]
pub mod tessellate;
pub mod text;
pub mod tile;

#[cfg(test)]
pub mod fixtures;

pub use color::Color;
pub use query::{FeatureHit, FeatureQuery};
pub use raster::{DecodedTile, RenderStats};
pub use style::{Layer, LayerKind, Source, Style, StyleError};
pub use tile::{plan_tile, plan_tile_at, SourceTileRequest, TilePlan};

/// Tile size used when the caller does not specify one. Matches the SDK cores'
/// `RasterLayerSource.DEFAULT_TILE_SIZE`.
pub const DEFAULT_TILE_SIZE: u32 = 512;

#[derive(Debug)]
pub enum RenderError {
    Style(StyleError),
    /// The requested tile size is zero or beyond what a pixmap can hold.
    BadTileSize(u32),
    /// PNG encoding failed.
    Encode(String),
    /// A fetched glyph range could not be parsed.
    Decode(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::Style(e) => write!(f, "{e}"),
            RenderError::BadTileSize(n) => write!(f, "invalid tile size: {n}"),
            RenderError::Decode(e) => write!(f, "decode error: {e}"),
            RenderError::Encode(e) => write!(f, "png encode failed: {e}"),
        }
    }
}

impl std::error::Error for RenderError {}

impl From<StyleError> for RenderError {
    fn from(e: StyleError) -> Self {
        RenderError::Style(e)
    }
}

/// A parsed style, ready to render tiles from.
///
/// Parsing once and reusing the renderer matters: a real style has hundreds of
/// layers, and re-parsing per tile would dominate the render cost.
pub struct Renderer {
    style: Style,
    /// Glyphs the host has fetched so far, kept across tiles.
    ///
    /// One range covers 256 codepoints and serves every tile that needs those
    /// characters, so this fills quickly and then stops costing anything. It
    /// lives on the renderer rather than beside it because a restyle keeps the
    /// glyphs — a colour change does not alter what a label says.
    ///
    /// Behind a lock because the hosts render tiles on a pool: several threads
    /// read it while one adds a range. Without it the Android build crashed
    /// inside `add_glyphs` the moment more than one tile wanted glyphs at
    /// once. Reads are the common case by far, so a read/write lock rather
    /// than a mutex.
    glyphs: std::sync::RwLock<text::GlyphStore>,
    /// Neighbouring tiles decoded for their labels, kept so the ring around a
    /// tile is decoded once between the nine tiles that want it.
    label_tiles: decode_cache::DecodeCache,
    /// Source tiles decoded in full, kept for the same reason one level up:
    /// every child of a magnified tile decodes the whole of its ancestor, and
    /// two levels down that is sixteen decodes of one tile.
    source_tiles: decode_cache::DecodeCache,
    /// Whole source tiles triangulated at a magnified scale, keyed by source
    /// tile, output level and pixel size. A tile drawn two levels down from
    /// its source shares that source with fifteen siblings; each used to
    /// walk and triangulate the source again for its own sixteenth.
    #[cfg(feature = "tessellate")]
    tessellations:
        std::sync::RwLock<memory_cache::MemoryCache<TessellationKey, std::sync::Arc<tessellate::Tessellation>>>,
    /// The style's sprite sheet, once the host has fetched it. One sheet
    /// covers the whole style, so unlike glyphs there is nothing to accumulate
    /// -- it is either loaded or it is not.
    sprites: std::sync::RwLock<Option<sprite::SpriteSheet>>,
    /// How many dp of screen one tile covers where these tiles are shown.
    ///
    /// Not the same as the pixel size a render is asked for: a label pass is
    /// drawn at twice the pixels and scaled down, and a host may serve retina
    /// tiles. What this fixes is the **size the style draws at**, because a
    /// style's `text-size` and `line-width` are screen units:
    ///
    /// ```text
    /// paint scale = output pixels / display dp
    /// style zoom  = tile level + log2(display dp / 512)
    /// ```
    ///
    /// 512 is the usual answer and the default -- a raster source declared at
    /// 512 shows level z at map zoom z+1, which is the pairing the second line
    /// encodes. ArcGIS's 3D SceneView is the reason this is a knob: it puts a
    /// tile in a 256 dp slot whatever pixel size it was given, so a renderer
    /// that assumes 512 draws every label and every road at half size there.
    display_tile_size: u32,
}

/// One `{fontstack}/{range}.pbf` the renderer needs and does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlyphRequest {
    pub fontstack: String,
    /// First codepoint of the 256-wide range.
    pub range_start: u32,
}

impl GlyphRequest {
    /// Fills the `{fontstack}` and `{range}` placeholders of a style's
    /// `glyphs` template.
    pub fn url(&self, template: &str) -> String {
        template.replace("{fontstack}", &self.fontstack).replace(
            "{range}",
            &format!("{}-{}", self.range_start, self.range_start + 255),
        )
    }
}

/// The fontstack a glyph URL asked for, read back through the template that
/// made it: `https://h/{fontstack}/{range}.pbf` and `https://h/A%20B/0-255.pbf`
/// give `A B`. None when the URL does not fit the template.
fn fontstack_from_url(template: &str, url: &str) -> Option<String> {
    let (prefix, rest) = template.split_once("{fontstack}")?;
    let (middle, suffix) = rest.split_once("{range}")?;
    let inner = url.strip_prefix(prefix)?.strip_suffix(suffix)?;
    // The range is the last thing before the suffix and is all digits and
    // one dash; the fontstack is everything before the separator that
    // precedes it, whatever it contains.
    let range_start = inner
        .rfind(|c: char| !(c.is_ascii_digit() || c == '-'))
        .map_or(0, |i| i + inner[i..].chars().next().map_or(1, char::len_utf8));
    let head = inner[..range_start].strip_suffix(middle)?;
    if head.is_empty() {
        return None;
    }
    Some(percent_decode(head))
}

/// Undoes the `%XX` escapes a host may have put in a fontstack. Anything that
/// does not decode is left as it was.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_owned())
}

/// Whether `needle` appears anywhere in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Which tile of which source a cached decode belongs to.
type LabelTileKey = (String, u8, u32, u32);

/// How many neighbour decodes to keep. A screen is a dozen tiles and each
/// wants the eight around it, so this is about two screens' worth of ring.
const LABEL_TILE_CACHE: usize = 48;

/// Fully decoded source tiles kept. Far fewer than the label cache because a
/// full decode holds every layer: a street-zoom tile is megabytes, and the
/// working set is the handful of ancestors a screen magnifies from.
const SOURCE_TILE_CACHE: usize = 8;

/// Magnified triangulations kept. One per source tile per output level; a
/// screen magnifying from a handful of ancestors needs that handful.
#[cfg(feature = "tessellate")]
const TESSELLATION_CACHE: usize = 12;

/// (source, z, x, y) of the source tile, then the output level and pixel size
/// the triangulation was made for. Scale follows from the two levels.
#[cfg(feature = "tessellate")]
type TessellationKey = (String, u8, u32, u32, u8, u32, u8);

/// Where a style's sprite sheet lives: an index and the image it indexes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpriteRequest {
    pub json_url: String,
    pub png_url: String,
}

impl Renderer {
    pub fn new(style_json: &str) -> Result<Renderer, RenderError> {
        Ok(Renderer {
            style: Style::parse(style_json)?,
            glyphs: std::sync::RwLock::new(text::GlyphStore::new()),
            label_tiles: decode_cache::DecodeCache::new(LABEL_TILE_CACHE),
            source_tiles: decode_cache::DecodeCache::new(SOURCE_TILE_CACHE),
            #[cfg(feature = "tessellate")]
            tessellations: std::sync::RwLock::new(memory_cache::MemoryCache::new(TESSELLATION_CACHE, 32 << 20)),
            sprites: std::sync::RwLock::new(None),
            display_tile_size: DEFAULT_TILE_SIZE,
        })
    }

    pub fn from_style(style: Style) -> Renderer {
        Renderer {
            style,
            glyphs: std::sync::RwLock::new(text::GlyphStore::new()),
            label_tiles: decode_cache::DecodeCache::new(LABEL_TILE_CACHE),
            source_tiles: decode_cache::DecodeCache::new(SOURCE_TILE_CACHE),
            #[cfg(feature = "tessellate")]
            tessellations: std::sync::RwLock::new(memory_cache::MemoryCache::new(TESSELLATION_CACHE, 32 << 20)),
            sprites: std::sync::RwLock::new(None),
            display_tile_size: DEFAULT_TILE_SIZE,
        }
    }

    /// Tells the renderer how many dp one tile covers on screen.
    ///
    /// Hosts that serve tiles of a declared size pass that size; the default
    /// of 512 is what a raster source declared at 512 gets. See
    /// [`Renderer::display_tile_size`] for why it is not the pixel count.
    pub fn with_display_tile_size(mut self, dp: u32) -> Renderer {
        self.set_display_tile_size(dp);
        self
    }

    pub fn set_display_tile_size(&mut self, dp: u32) {
        self.display_tile_size = dp.max(1);
        self.forget_tessellations();
    }

    /// Triangulations depend on the style and on the paint scale; both of
    /// those changing means starting over.
    fn forget_tessellations(&self) {
        #[cfg(feature = "tessellate")]
        if let Ok(mut cache) = self.tessellations.write() {
            cache.clear();
        }
    }

    #[cfg(feature = "tessellate")]
    fn cached_tessellation(
        &self,
        key: &TessellationKey,
    ) -> Option<std::sync::Arc<tessellate::Tessellation>> {
        self.tessellations.write().ok()?.get(key)
    }

    #[cfg(feature = "tessellate")]
    fn remember_tessellation(
        &self,
        key: TessellationKey,
        t: std::sync::Arc<tessellate::Tessellation>,
    ) {
        let Ok(mut cache) = self.tessellations.write() else {
            return;
        };
        let cost = t.vertices.capacity() * std::mem::size_of::<f32>()
            + t.batches.capacity() * std::mem::size_of::<tessellate::Batch>()
            + std::mem::size_of::<tessellate::Tessellation>() + key.0.capacity();
        cache.insert(key, t, cost);
    }

    /// dp of screen one tile covers. See the field for the two rules it sets.
    pub fn display_tile_size(&self) -> u32 {
        self.display_tile_size
    }

    // A finer target grid is a subdivision of the canonical vector tile.
    // Its crop keeps the parent's style zoom and magnified paint sizes.
    fn effective_display_tile_size(&self) -> f64 {
        self.display_tile_size as f64 / 2f64.powi(EXTRA_SOURCE_ZOOM_OFFSET.with(|current| current.get()) as i32)
    }

    /// The zoom the style is read at for a tile of this level.
    ///
    /// A tile is drawn for the zoom it will be *shown* at, which is its level
    /// plus however many doublings its display size is above 256 dp, less the
    /// one that 512 already carries.
    fn style_zoom(&self, z: u8) -> f64 {
        z as f64 + (self.effective_display_tile_size() / DEFAULT_TILE_SIZE as f64).log2()
    }

    /// Style units to pixels, for a render asked for at `tile_size` pixels.
    fn paint_scale(&self, tile_size: u32) -> f32 {
        tile_size as f32 / self.effective_display_tile_size() as f32
    }

    /// The style's `glyphs` URL template, if it has one.
    pub fn glyphs_url_template(&self) -> Option<&str> {
        self.style.glyphs.as_deref()
    }

    /// The two URLs the style's sprite lives at, for the given pixel ratio.
    ///
    /// A sprite URL names a pair rather than a file: `sprite.json` says where
    /// each icon sits inside `sprite.png`. A ratio above 1 asks for the `@2x`
    /// pair, which is what a style ships for dense screens.
    pub fn sprite_urls(&self, pixel_ratio: u32) -> Option<SpriteRequest> {
        let base = self.style.sprite.as_deref()?;
        let suffix = if pixel_ratio > 1 { "@2x" } else { "" };
        Some(SpriteRequest {
            json_url: format!("{base}{suffix}.json"),
            png_url: format!("{base}{suffix}.png"),
        })
    }

    /// Takes the fetched pair and keeps the sheet. Returns how many icons it
    /// holds.
    pub fn add_sprite(&self, json: &str, png: &[u8]) -> Result<usize, RenderError> {
        let mut sheet = sprite::SpriteSheet::parse(json, png)
            .map_err(|e| RenderError::Decode(e.to_string()))?;
        sheet.set_id(self.style.sprite_id.clone());
        let count = sheet.len();
        let mut slot = self
            .sprites
            .write()
            .map_err(|_| RenderError::Decode("sprite sheet poisoned".into()))?;
        *slot = Some(sheet);
        Ok(count)
    }

    /// Whether this tile has to be rasterised on the CPU.
    ///
    /// Complex visible polygons use the scanline rasteriser to avoid expensive
    /// GPU triangulation. Small tiles skip the geometry decode for this check.
    ///
    /// The GPU path draws flat-coloured triangles, and a patterned fill needs
    /// an image repeated across the polygon, so a tile that has one is drawn
    /// the slower way rather than drawn wrong.
    ///
    /// It is answered from the tile and not from the style alone, because the
    /// style alone answers "yes" far too often: the sample basemap paints
    /// prisons, building sites and danger areas with a pattern and puts no
    /// minzoom on any of them, so every tile at every zoom would have taken
    /// the slow path for three layers that appear on almost none of them.
    ///
    /// The pattern test is whether the tile carries the layer at all, and it is made
    /// by looking for the layer's name in the undecoded bytes -- a name that
    /// happens to appear as a property value costs that one tile the slower
    /// path, which is a better trade than decoding every tile twice to find
    /// out.
    pub fn needs_cpu(&self, z: u8, tile_data: &[Option<&[u8]>]) -> bool {
        let zoom = self.style_zoom(z);
        let patterned = self.style
            .layers
            .iter()
            .filter(|layer| {
                layer.is_visible()
                    && layer.applies_at(zoom)
                    && (layer.paint.contains_key("fill-pattern")
                        || layer.paint.contains_key("line-pattern"))
            })
            .any(|layer| {
                let Some(name) = layer.source_layer.as_deref() else {
                    return false;
                };
                tile_data
                    .iter()
                    .flatten()
                    .any(|bytes| contains(bytes, name.as_bytes()))
            });
        if patterned {
            return true;
        }

        // Earcut's hole joining can take seconds for large forest polygons.
        // The scanline rasteriser handles the same geometry without that
        // triangulation. Ordinary tiles keep the GPU path; decode only inputs
        // big enough to contain a polygon over the vertex budget.
        const MAX_GPU_POLYGON_VERTICES: usize = 16_384;
        let fills: Vec<_> = self.style.layers.iter().filter(|layer| {
            layer.kind == LayerKind::Fill && layer.is_visible() && layer.applies_at(zoom)
        }).collect();
        if fills.is_empty() {
            return false;
        }
        for bytes in tile_data.iter().flatten() {
            if bytes.len() < MAX_GPU_POLYGON_VERTICES * 2 {
                continue;
            }
            let Ok(tile) = mvt::decode(bytes) else { continue };
            for layer in &fills {
                let Some(data) = layer.source_layer.as_deref().and_then(|name| tile.layer(name)) else {
                    continue;
                };
                let filter = filter::CompiledFilter::compile(layer.filter.as_ref(), data, zoom);
                if data.features.iter().any(|feature| {
                    feature.geom_type == model::GeomType::Polygon
                        && feature.parts.iter().map(Vec::len).sum::<usize>() > MAX_GPU_POLYGON_VERTICES
                        && filter.matches(data, feature)
                }) {
                    return true;
                }
            }
        }
        false
    }

    pub fn has_sprite(&self) -> bool {
        self.sprites.read().map(|s| s.is_some()).unwrap_or(false)
    }

    /// Whether the style names a sprite that has not been supplied yet.
    pub fn needs_sprite(&self) -> bool {
        self.style.sprite.is_some() && !self.has_sprite()
    }

    /// Takes one fetched `.pbf` and keeps its glyphs.
    ///
    /// `&self` rather than `&mut self`: the hosts hold one renderer behind a
    /// raw handle and call it from a thread pool, so exclusivity has to be
    /// real rather than promised by a signature.
    pub fn add_glyphs(&self, pbf: &[u8]) -> Result<usize, RenderError> {
        let stacks = glyphs::decode(pbf).map_err(|e| RenderError::Decode(e.to_string()))?;
        let mut store = self
            .glyphs
            .write()
            .map_err(|_| RenderError::Decode("glyph store poisoned".into()))?;
        let mut added = 0;
        for stack in stacks {
            added += stack.glyphs.len();
            store.insert(stack);
        }
        Ok(added)
    }

    /// Adds the glyphs fetched from `url`, one of the URLs the style's
    /// `glyphs` template names, filed under the font that URL asked for.
    ///
    /// Prefer this to [`Renderer::add_glyphs`]. A glyph PBF names its font
    /// inside, and servers do not always use the name the style asked for --
    /// the Protomaps fonts answer `Noto Sans Regular` with a stack called
    /// `Sans Regular`. Filed under the inner name the glyphs are never found
    /// and the labels never draw. MapLibre files them under the requested
    /// name, and so does this. When `url` does not fit the template it falls
    /// back to the inner name, as `add_glyphs` does.
    pub fn add_glyphs_for_url(&self, url: &str, pbf: &[u8]) -> Result<usize, RenderError> {
        let mut stacks = glyphs::decode(pbf).map_err(|e| RenderError::Decode(e.to_string()))?;
        let requested = self
            .glyphs_url_template()
            .and_then(|template| fontstack_from_url(template, url));
        if let Some(name) = requested {
            // A response may carry several stacks; only a single one can be
            // the font that was asked for.
            if let [stack] = stacks.as_mut_slice() {
                stack.name = name;
            }
        }
        let mut store = self
            .glyphs
            .write()
            .map_err(|_| RenderError::Decode("glyph store poisoned".into()))?;
        let mut added = 0;
        for stack in stacks {
            added += stack.glyphs.len();
            store.insert(stack);
        }
        Ok(added)
    }

    pub fn has_glyphs(&self) -> bool {
        self.glyphs.read().map(|s| !s.is_empty()).unwrap_or(false)
    }

    /// What this tile's labels need and the renderer does not have.
    ///
    /// Ranges depend on the text in the tile, so this is answered after the
    /// tile is decoded rather than up front — fetching every range a font
    /// could have means 82 files for CJK alone, nearly all of them unused.
    pub fn needed_glyphs(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Vec<GlyphRequest> {
        let plan = self.plan(z, x, y);
        let decoded = self.decode_plan_labels(&plan, tile_data);
        let Ok(store) = self.glyphs.read() else {
            return Vec::new();
        };
        symbol::needed_glyphs(&self.style, self.style_zoom(z), &decoded, &store)
    }

    pub fn style(&self) -> &Style {
        &self.style
    }

    /// Replaces the style, keeping the renderer (and therefore any caches the
    /// host holds around it) alive.
    ///
    /// Restyling never invalidates fetched vector tiles: the geometry is
    /// unchanged, only the paint applied to it. That is what makes live
    /// recolouring cheap — no refetch, just a re-rasterise.
    pub fn set_style(&mut self, style_json: &str) -> Result<(), RenderError> {
        self.style = Style::parse(style_json)?;
        self.forget_tessellations();
        Ok(())
    }

    /// Supplies tile URLs for a source that only carried a TileJSON `url`.
    /// The host resolves TileJSON, because I/O stays on the host side.
    pub fn set_source_tiles(
        &mut self,
        source_id: &str,
        tiles: Vec<String>,
        minzoom: Option<u8>,
        maxzoom: Option<u8>,
    ) -> bool {
        self.style
            .set_source_tiles(source_id, tiles, minzoom, maxzoom)
    }

    /// Sources whose style entry has a TileJSON `url` but no inline `tiles`.
    /// The host must resolve each of these before rendering.
    pub fn unresolved_sources(&self) -> Vec<&Source> {
        self.style
            .sources
            .values()
            .filter(|s| s.is_vector() && s.tiles.is_empty() && s.url.is_some())
            .collect()
    }

    /// Credits the style's sources ask to be shown, in layer order.
    ///
    /// The host has to display these. A style is data under someone's licence
    /// -- the sample basemap draws OpenStreetMap, which requires the credit --
    /// and this renderer reads that credit out of the style and then hands it
    /// on rather than dropping it on the floor. May contain HTML.
    pub fn attributions(&self) -> Vec<String> {
        self.style.attributions()
    }

    /// Layer `type` values present in the style that this renderer will skip.
    pub fn unsupported_layer_types(&self) -> Vec<String> {
        self.style.unsupported_layer_types()
    }

    /// Human-readable reasons the current style may not render as intended.
    ///
    /// Worth surfacing to the user: the failure mode that matters is a blank
    /// tile, and a style this renderer cannot use should say so rather than
    /// quietly produce nothing.
    pub fn diagnostics(&self) -> Vec<String> {
        self.style.diagnostics()
    }

    /// The source tiles needed to draw `z/x/y`, in the order the bytes must be
    /// passed back to [`Renderer::render`].
    pub fn plan(&self, z: u8, x: u32, y: u32) -> TilePlan {
        plan_tile_at(
            &self.style,
            z,
            x,
            y,
            self.style_zoom(z),
            self.source_zoom_offset(),
        )
    }

    /// How many levels shallower than the tile its data is read from.
    ///
    /// A tile shown across 256 dp sits where a 512 dp host would show the
    /// level above it, so it has to be drawn from that level's data as well as
    /// its paint -- otherwise two hosts looking at the same ground draw
    /// different maps, because a vector source's content changes by level.
    ///
    /// Never negative: sourcing *deeper* than the tile would mean fetching
    /// four tiles for one, which is not what magnification does, and a host
    /// that shows tiles larger than 512 dp is better served by the level it
    /// was given.
    fn source_zoom_offset(&self) -> u8 {
        let levels = (DEFAULT_TILE_SIZE as f64 / self.display_tile_size as f64).log2();
        let base = if levels <= 0.0 { 0 } else { levels.round() as u8 };
        base.saturating_add(EXTRA_SOURCE_ZOOM_OFFSET.with(|current| current.get()))
    }

    /// Draws the whole source tile that `z/x/y` reads from, at the resolution
    /// its children are drawn at, in one go.
    ///
    /// When a tile is magnified from a shallower level, every child of that
    /// source repeats the same work: decode it (cached), walk its features
    /// through the window, tessellate, rasterise its share. Sixteen children
    /// of one source do that sixteen times for one tile's worth of data. This
    /// draws it once, over a surface `2^offset` tiles across, which the host
    /// can cut into the tiles the map asked for.
    ///
    /// Returns the pixmap and how many tiles it is across. When nothing is
    /// magnified the block is one tile and this is the ordinary path.
    #[doc(hidden)]
    pub fn render_source_block(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<(tiny_skia::Pixmap, u32), RenderError> {
        let across = self.source_zoom_offset();
        let block_z = z.saturating_sub(across);
        let block_x = x >> across;
        let block_y = y >> across;
        let tiles_across = 1u32 << across;
        let out_size = tile_size
            .checked_mul(tiles_across)
            .ok_or(RenderError::BadTileSize(tile_size))?;
        if out_size == 0 || out_size > 8192 {
            return Err(RenderError::BadTileSize(out_size));
        }

        // The block is its own source tile drawn whole, so no magnification --
        // but the style is read at the *child's* zoom, which is what makes the
        // pieces match the tiles they replace.
        let plan = plan_tile_at(
            &self.style,
            block_z,
            block_x,
            block_y,
            self.style_zoom(z),
            0,
        );
        let decoded = self.decode_plan(&plan, tile_data);
        let store = self
            .glyphs
            .read()
            .map_err(|_| RenderError::Decode("glyph store poisoned".into()))?;
        let sprites = self
            .sprites
            .read()
            .map_err(|_| RenderError::Decode("sprite sheet poisoned".into()))?;
        let (pixmap, _) = raster::render_with_glyphs(
            &self.style,
            self.style_zoom(z),
            out_size,
            self.effective_display_tile_size() as f32 * tiles_across as f32,
            &decoded,
            &store,
            sprites.as_ref(),
            (block_x, block_y),
        )
        .ok_or(RenderError::BadTileSize(out_size))?;
        Ok((pixmap, tiles_across))
    }

    /// The plan a block render needs: the source tile whole, not a quadrant.
    #[doc(hidden)]
    pub fn plan_source_block(&self, z: u8, x: u32, y: u32) -> TilePlan {
        let across = self.source_zoom_offset();
        plan_tile_at(
            &self.style,
            z.saturating_sub(across),
            x >> across,
            y >> across,
            self.style_zoom(z),
            0,
        )
    }

    /// Rasterises `z/x/y` and returns PNG bytes.
    ///
    /// `tile_data` is positional against `self.plan(z, x, y).requests`; entries
    /// may be `None` where a fetch 404'd or returned an empty tile. Extra or
    /// missing trailing entries are tolerated — a missing source just means
    /// that source contributes nothing.
    pub fn render(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<Vec<u8>, RenderError> {
        let pixmap = self.render_pixmap(z, x, y, tile_size, tile_data)?.0;
        pixmap
            .encode_png()
            .map_err(|e| RenderError::Encode(e.to_string()))
    }

    /// Tessellates `z/x/y` into the flat buffer the GPU bindings hand to their
    /// host language.
    ///
    /// The packing is deliberately one array of `f32` rather than a struct: it
    /// crosses JNI as a single `float[]` and the C ABI as a single allocation,
    /// with no per-batch marshalling on either side. Layout:
    ///
    /// ```text
    /// [0]                     extent in tile units
    /// [1]                     1.0 if the style has a background colour
    /// [2..6]                  background rgba
    /// [6]                     batch count B
    /// [7..13]                 timings: decode, tessellate, filter compile, fill, line, spare
    /// [13 .. 13+B*2]          per batch: first vertex, vertex count
    /// [13+B*2 ..]             vertices: x, y, r, g, b, a
    /// ```
    ///
    /// `tile_data` is positional against the plan, exactly as in
    /// [`Renderer::render`].
    #[cfg(feature = "tessellate")]
    pub fn tessellate_packed(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<Vec<f32>, RenderError> {
        if tile_size == 0 || tile_size > 8192 {
            return Err(RenderError::BadTileSize(tile_size));
        }

        let plan = self.plan(z, x, y);
        let decode_started = crate::clock::Stopwatch::start();
        let mut decoded: Vec<(&SourceTileRequest, std::sync::Arc<model::Tile>)> =
            Vec::with_capacity(plan.requests.len());
        for (request, data) in plan
            .requests
            .iter()
            .zip(tile_data.iter().chain(std::iter::repeat(&None)))
        {
            let Some(bytes) = data else { continue };
            if bytes.is_empty() {
                continue;
            }
            // Neighbours are in the plan for the label pass, which happens on
            // the CPU afterwards; there is nothing here to tessellate from
            // them.
            if request.labels_only {
                continue;
            }
            // Decoded once per source tile, not once per child of it: the
            // same cache the CPU path reads.
            let key = (request.source_id.clone(), request.z, request.x, request.y);
            let Some(tile) = self
                .source_tiles
                .get_or_decode(key, || mvt::decode(bytes).ok())
            else {
                continue;
            };
            decoded.push((request, tile));
        }
        let decode_ms = decode_started.ms();

        let tessellate_started = crate::clock::Stopwatch::start();
        let magnified = !decoded.is_empty() && decoded.iter().all(|(r, _)| r.scale > 1.0);
        let result = if magnified {
            self.tessellate_from_sources(z, tile_size, &decoded)
        } else {
            let views: Vec<tessellate::DecodedTile<'_>> = decoded
                .iter()
                .map(|(request, tile)| tessellate::DecodedTile {
                    source_id: &request.source_id,
                    tile,
                    scale: request.scale,
                    offset_x: request.offset_x,
                    offset_y: request.offset_y,
                })
                .collect();
            tessellate::tessellate(
                &self.style,
                self.style_zoom(z),
                tile_size,
                self.effective_display_tile_size() as f32,
                &views,
            )
        };
        let tessellate_ms = tessellate_started.ms();

        let mut packed = Vec::with_capacity(13 + result.batches.len() * 2 + result.vertices.len());
        packed.push(result.extent as f32);
        match result.background {
            Some(color) => packed.extend_from_slice(&[1.0, color.r, color.g, color.b, color.a]),
            None => packed.extend_from_slice(&[0.0; 5]),
        }
        packed.push(result.batches.len() as f32);
        packed.extend_from_slice(&[
            decode_ms,
            tessellate_ms,
            result.stats.filter_compile_ms,
            result.stats.fill_ms,
            result.stats.line_ms,
            result.stats.feature_loop_ms,
        ]);
        for batch in &result.batches {
            packed.extend_from_slice(&[batch.first_vertex as f32, batch.vertex_count as f32]);
        }
        packed.extend_from_slice(&result.vertices);
        Ok(packed)
    }

    /// A magnified tile cut out of whole-source-tile triangulations.
    ///
    /// Each source tile is triangulated once at this level's scale (offset
    /// zero, no window) and kept in [`Renderer::tessellations`]; a child is
    /// then that triangulation moved into place and clipped, which is a pass
    /// over the vertices instead of over the features. Sources are merged in
    /// style layer order, since a batch is one style layer and a style reads
    /// each layer from exactly one source.
    #[cfg(feature = "tessellate")]
    fn tessellate_from_sources(
        &self,
        z: u8,
        tile_size: u32,
        decoded: &[(&SourceTileRequest, std::sync::Arc<model::Tile>)],
    ) -> tessellate::Tessellation {
        let zoom = self.style_zoom(z);
        let mut parts: Vec<(tessellate::Tessellation, f32)> = Vec::with_capacity(decoded.len());
        for (request, tile) in decoded {
            let key = (
                request.source_id.clone(),
                request.z,
                request.x,
                request.y,
                z,
                tile_size,
                EXTRA_SOURCE_ZOOM_OFFSET.with(|current| current.get()),
            );
            let whole = match self.cached_tessellation(&key) {
                Some(whole) => whole,
                None => {
                    let view = tessellate::DecodedTile {
                        source_id: &request.source_id,
                        tile,
                        scale: request.scale,
                        offset_x: 0.0,
                        offset_y: 0.0,
                    };
                    let whole = std::sync::Arc::new(tessellate::tessellate_with(
                        &self.style,
                        zoom,
                        tile_size,
                        self.effective_display_tile_size() as f32,
                        std::slice::from_ref(&view),
                        false,
                    ));
                    self.remember_tessellation(key, whole.clone());
                    whole
                }
            };
            // The child's origin, in the whole tile's own extent: `project`
            // subtracts `offset * extent` before scaling.
            let whole_extent = whole.extent as f32;
            let dx = -request.offset_x * whole_extent * request.scale;
            let dy = -request.offset_y * whole_extent * request.scale;
            parts.push((
                tessellate::translated_clip(&whole, 1.0, dx, dy, whole_extent, whole_extent / 64.0),
                request.scale,
            ));
        }
        if parts.len() == 1 {
            return parts.pop().map(|(t, _)| t).unwrap_or_default();
        }
        // Several sources: unify extents to the first one's and interleave the
        // batches in style order.
        let extent = parts.first().map(|(t, _)| t.extent).unwrap_or(4096).max(1);
        let order: std::collections::HashMap<&str, usize> = self
            .style
            .layers
            .iter()
            .enumerate()
            .map(|(i, layer)| (layer.id.as_str(), i))
            .collect();
        let mut merged = tessellate::Tessellation {
            extent,
            background: parts.iter().find_map(|(t, _)| t.background),
            ..Default::default()
        };
        let mut batches: Vec<(usize, usize, usize)> = Vec::new(); // (layer order, part, batch)
        for (pi, (part, _)) in parts.iter().enumerate() {
            for (bi, batch) in part.batches.iter().enumerate() {
                batches.push((
                    order
                        .get(batch.layer_id.as_str())
                        .copied()
                        .unwrap_or(usize::MAX),
                    pi,
                    bi,
                ));
            }
        }
        batches.sort_by_key(|(o, pi, bi)| (*o, *pi, *bi));
        for (_, pi, bi) in batches {
            let (part, _) = &parts[pi];
            let batch = &part.batches[bi];
            let unify = extent as f32 / part.extent.max(1) as f32;
            let first = batch.first_vertex as usize * tessellate::VERTEX_STRIDE;
            let end = first + batch.vertex_count as usize * tessellate::VERTEX_STRIDE;
            let start = merged.vertices.len();
            for v in part.vertices[first..end].chunks_exact(tessellate::VERTEX_STRIDE) {
                merged.vertices.extend_from_slice(&[
                    v[0] * unify,
                    v[1] * unify,
                    v[2],
                    v[3],
                    v[4],
                    v[5],
                ]);
            }
            merged.batches.push(tessellate::Batch {
                first_vertex: (start / tessellate::VERTEX_STRIDE) as u32,
                vertex_count: batch.vertex_count,
                layer_id: batch.layer_id.clone(),
            });
        }
        merged
    }

    /// Same as [`Renderer::render`] but returns the pixmap, for callers that
    /// want raw RGBA or their own encoder.
    pub fn render_pixmap(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<(tiny_skia::Pixmap, RenderStats), RenderError> {
        self.render_pixmap_inner(z, x, y, tile_size, tile_data, true)
    }

    /// Renders the tile's geometry alone: fills, lines, circles, patterns --
    /// everything except labels and icons.
    ///
    /// For a host that stacks two tile layers: a geometry layer that never
    /// changes once drawn, and a label layer above it that alone is refreshed
    /// when glyphs arrive. Splitting them means glyphs invalidate the cheap
    /// transparent overlay rather than the whole picture.
    pub fn render_geometry(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<Vec<u8>, RenderError> {
        let pixmap = self
            .render_pixmap_inner(z, x, y, tile_size, tile_data, false)?
            .0;
        pixmap
            .encode_png()
            .map_err(|e| RenderError::Decode(e.to_string()))
    }

    fn render_pixmap_inner(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
        with_labels: bool,
    ) -> Result<(tiny_skia::Pixmap, RenderStats), RenderError> {
        if tile_size == 0 || tile_size > 8192 {
            return Err(RenderError::BadTileSize(tile_size));
        }

        let plan = self.plan(z, x, y);
        let decoded = self.decode_plan(&plan, tile_data);

        let empty_store = text::GlyphStore::new();
        let store;
        let sprites;
        let (store_ref, sprites_ref): (&text::GlyphStore, Option<&sprite::SpriteSheet>) =
            if with_labels {
                store = self
                    .glyphs
                    .read()
                    .map_err(|_| RenderError::Decode("glyph store poisoned".into()))?;
                sprites = self
                    .sprites
                    .read()
                    .map_err(|_| RenderError::Decode("sprite sheet poisoned".into()))?;
                (&store, sprites.as_ref())
            } else {
                (&empty_store, None)
            };
        raster::render_with_glyphs(
            &self.style,
            self.style_zoom(z),
            tile_size,
            self.effective_display_tile_size() as f32,
            &decoded,
            store_ref,
            sprites_ref,
            (x, y),
        )
        .ok_or(RenderError::BadTileSize(tile_size))
    }

    /// The em size of every label this tile would place, in target pixels.
    ///
    /// For measurement rather than drawing: a claim about labels being too
    /// small to read is worth checking against what the pass actually
    /// produces.
    #[doc(hidden)]
    pub fn label_sizes(&self, z: u8, tile_size: u32, tile_data: &[Option<&[u8]>]) -> Vec<f32> {
        let plan = self.plan(z, 0, 0);
        let decoded = self.decode_plan_labels(&plan, tile_data);
        let decoded = &decoded[..];
        let Ok(store) = self.glyphs.read() else {
            return Vec::new();
        };
        let Ok(sprites) = self.sprites.read() else {
            return Vec::new();
        };
        let paint_scale = self.paint_scale(tile_size);
        let labels = symbol::collect(
            &self.style,
            symbol::Target {
                zoom: self.style_zoom(z),
                tile_size,
                paint_scale,
                xy: (0, 0),
            },
            decoded,
            &store,
            sprites.as_ref(),
        );
        symbol::place(labels)
            .into_iter()
            .filter(|label| symbol::touches_tile(label.ink_bounds, tile_size))
            .collect::<Vec<_>>()
            .iter()
            .map(|label| label.paint.size)
            .collect()
    }

    /// Every label this tile places, with what it says and where it lands.
    /// For working out why one is missing.
    #[doc(hidden)]
    pub fn label_report(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Vec<(String, [f32; 4], f64)> {
        let Ok(store) = self.glyphs.read() else {
            return Vec::new();
        };
        let Ok(sprites) = self.sprites.read() else {
            return Vec::new();
        };
        let plan = self.plan(z, x, y);
        let decoded = self.decode_plan_labels(&plan, tile_data);
        let paint_scale = self.paint_scale(tile_size);
        let labels = symbol::collect(
            &self.style,
            symbol::Target {
                zoom: self.style_zoom(z),
                tile_size,
                paint_scale,
                xy: (x, y),
            },
            &decoded,
            &store,
            sprites.as_ref(),
        );
        symbol::place(labels)
            .into_iter()
            .filter(|label| symbol::touches_tile(label.ink_bounds, tile_size))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|label| (label.content, label.bounds, label.sort_key))
            .collect()
    }

    /// Draws this tile's labels onto an RGBA buffer someone else rasterised.
    ///
    /// The GPU path tessellates fills and lines and knows nothing about
    /// glyphs, so without this a style with labels either loses them or gives
    /// up the GPU. The label pass does not care how the pixels underneath were
    /// made — it composites onto them — so it runs over the readback.
    ///
    /// `rgba` is `tile_size * tile_size * 4` bytes and is modified in place.
    pub fn draw_labels_onto(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        rgba: &mut [u8],
        tile_data: &[Option<&[u8]>],
    ) -> Result<usize, RenderError> {
        let expected = (tile_size as usize) * (tile_size as usize) * 4;
        if rgba.len() != expected {
            return Err(RenderError::Decode(format!(
                "rgba buffer is {} bytes, expected {expected}",
                rgba.len()
            )));
        }
        let store = self
            .glyphs
            .read()
            .map_err(|_| RenderError::Decode("glyph store poisoned".into()))?;
        let sprites = self
            .sprites
            .read()
            .map_err(|_| RenderError::Decode("sprite sheet poisoned".into()))?;
        if store.is_empty() && sprites.is_none() {
            return Ok(0);
        }

        let t0 = crate::clock::Stopwatch::start();
        let plan = self.plan(z, x, y);
        let decoded = self.decode_plan_labels(&plan, tile_data);
        let decode_ms = t0.ms();
        let t1 = crate::clock::Stopwatch::start();
        let paint_scale = self.paint_scale(tile_size);
        let labels = symbol::collect(
            &self.style,
            symbol::Target {
                zoom: self.style_zoom(z),
                tile_size,
                paint_scale,
                xy: (x, y),
            },
            &decoded,
            &store,
            sprites.as_ref(),
        );
        let placed = symbol::place(labels)
            .into_iter()
            .filter(|label| symbol::touches_tile(label.ink_bounds, tile_size))
            .collect::<Vec<_>>();
        let collect_ms = t1.ms();
        if placed.is_empty() {
            return Ok(0);
        }

        let Some(mut pixmap) = tiny_skia::Pixmap::new(tile_size, tile_size) else {
            return Err(RenderError::BadTileSize(tile_size));
        };
        // Copied in and out rather than wrapped: `Pixmap::from_vec` demands
        // premultiplied data and rejects anything else, and a readback whose
        // alpha is saturated is both at once. Copying sidesteps having to
        // prove that at the type level for a buffer that came from GL.
        let t2 = crate::clock::Stopwatch::start();
        pixmap.data_mut().copy_from_slice(rgba);
        symbol::draw(&mut pixmap, &placed, &store, sprites.as_ref());
        rgba.copy_from_slice(pixmap.data());
        if std::env::var("MVT_PROFILE").is_ok() {
            eprintln!(
                "LABELPHASE decode={decode_ms:.1} collect={collect_ms:.1} draw={:.1} n={}",
                t2.ms(),
                placed.len()
            );
        }
        Ok(placed.len())
    }

    /// Draws labels onto a fresh transparent pixmap and returns its native
    /// premultiplied RGBA storage.
    ///
    /// Android's split label layer uses this instead of passing a 4 MiB Java
    /// byte array in and out. The returned Vec can be exposed as a direct
    /// buffer and handed straight to the PNG encoder.
    pub fn render_labels_rgba(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<(Vec<u8>, usize), RenderError> {
        if tile_size == 0 || tile_size > 8192 {
            return Err(RenderError::BadTileSize(tile_size));
        }
        let store = self
            .glyphs
            .read()
            .map_err(|_| RenderError::Decode("glyph store poisoned".into()))?;
        let sprites = self
            .sprites
            .read()
            .map_err(|_| RenderError::Decode("sprite sheet poisoned".into()))?;
        if store.is_empty() && sprites.is_none() {
            return Ok((Vec::new(), 0));
        }

        let plan = self.plan(z, x, y);
        let decoded = self.decode_plan_labels(&plan, tile_data);
        let paint_scale = self.paint_scale(tile_size);
        let labels = symbol::collect(
            &self.style,
            symbol::Target {
                zoom: self.style_zoom(z),
                tile_size,
                paint_scale,
                xy: (x, y),
            },
            &decoded,
            &store,
            sprites.as_ref(),
        );
        let placed = symbol::place(labels)
            .into_iter()
            .filter(|label| symbol::touches_tile(label.ink_bounds, tile_size))
            .collect::<Vec<_>>();
        if placed.is_empty() {
            return Ok((Vec::new(), 0));
        }

        let Some(mut pixmap) = tiny_skia::Pixmap::new(tile_size, tile_size) else {
            return Err(RenderError::BadTileSize(tile_size));
        };
        symbol::draw(&mut pixmap, &placed, &store, sprites.as_ref());
        Ok((pixmap.take(), placed.len()))
    }

    /// The same as [`Renderer::render_labels_rgba`], encoded as a PNG.
    ///
    /// For hosts with no encoder of their own. A browser would otherwise have
    /// to round-trip the pixels through a canvas to get an image a raster layer
    /// can load, which costs more than the drawing did.
    ///
    /// The PNG carries **straight** alpha, unlike the raw buffer: encoding
    /// un-premultiplies, which is what stops every halo coming out grey. An
    /// empty result means nothing was placed and the caller should serve one
    /// shared transparent tile.
    pub fn render_labels_png(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        tile_data: &[Option<&[u8]>],
    ) -> Result<(Vec<u8>, usize), RenderError> {
        let (pixels, placed) = self.render_labels_rgba(z, x, y, tile_size, tile_data)?;
        if placed == 0 || pixels.is_empty() {
            return Ok((Vec::new(), placed));
        }
        let pixmap = tiny_skia::Pixmap::from_vec(
            pixels,
            tiny_skia::IntSize::from_wh(tile_size, tile_size)
                .ok_or(RenderError::BadTileSize(tile_size))?,
        )
        .ok_or(RenderError::BadTileSize(tile_size))?;
        let png = pixmap
            .encode_png()
            .map_err(|e| RenderError::Decode(format!("label tile would not encode: {e}")))?;
        Ok((png, placed))
    }

    /// The features in `z/x/y` that a query asks for.
    ///
    /// Tiles are passed as for [`Self::render`]. Only the tile's own
    /// requests are read -- the neighbours fetched for label placement lie
    /// outside the tile and are their own tiles' to report -- and a
    /// magnified ancestor reports only the quadrant this tile shows.
    ///
    /// `filter_json` is a MapLibre filter expression; a string that will not
    /// parse is an error rather than a silent match-all, because a search
    /// that quietly returns everything looks exactly like one that worked.
    #[allow(clippy::too_many_arguments)]
    pub fn query_features(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_data: &[Option<&[u8]>],
        source_layer: Option<&str>,
        filter_json: Option<&str>,
        text: Option<&str>,
        limit: usize,
    ) -> Result<Vec<query::FeatureHit>, RenderError> {
        let filter = match filter_json {
            Some(text) if !text.trim().is_empty() => Some(
                serde_json::from_str::<serde_json::Value>(text)
                    .map_err(|e| RenderError::Decode(format!("filter: {e}")))?,
            ),
            _ => None,
        };
        let query = query::FeatureQuery {
            source_layer: source_layer.map(str::to_owned),
            filter,
            text: text.filter(|t| !t.is_empty()).map(str::to_owned),
            limit,
        };
        let plan = self.plan(z, x, y);
        let mut hits = Vec::new();
        for (request, data) in plan
            .requests
            .iter()
            .zip(tile_data.iter().chain(std::iter::repeat(&None)))
        {
            if request.labels_only {
                continue;
            }
            let Some(bytes) = data else { continue };
            if bytes.is_empty() {
                continue;
            }
            let key = (request.source_id.clone(), request.z, request.x, request.y);
            let Some(tile) = self
                .source_tiles
                .get_or_decode(key, || mvt::decode(bytes).ok())
            else {
                continue;
            };
            for layer in &tile.layers {
                let extent = layer.extent as f32;
                // The part of the source tile this target tile shows.
                let span = extent / request.scale;
                let window = [
                    request.offset_x * extent,
                    request.offset_y * extent,
                    request.offset_x * extent + span,
                    request.offset_y * extent + span,
                ];
                let frame = query::TileFrame {
                    z: request.z,
                    x: request.x,
                    y: request.y,
                    extent: layer.extent,
                };
                query::find_in_layer(
                    &request.source_id,
                    layer,
                    frame,
                    window,
                    &query,
                    plan.zoom,
                    &mut hits,
                );
                if query.limit > 0 && hits.len() >= query.limit {
                    return Ok(hits);
                }
            }
        }
        Ok(hits)
    }

    /// [`Self::query_features`] as the JSON the bindings hand across.
    #[allow(clippy::too_many_arguments)]
    pub fn query_features_json(
        &self,
        z: u8,
        x: u32,
        y: u32,
        tile_data: &[Option<&[u8]>],
        source_layer: Option<&str>,
        filter_json: Option<&str>,
        text: Option<&str>,
        limit: usize,
    ) -> Result<String, RenderError> {
        let hits =
            self.query_features(z, x, y, tile_data, source_layer, filter_json, text, limit)?;
        Ok(query::hits_to_json(&hits))
    }

    /// Decodes whatever arrived for a plan, in the plan's own order.
    fn decode_plan(&self, plan: &TilePlan, tile_data: &[Option<&[u8]>]) -> Vec<DecodedTile> {
        self.decode_plan_inner(plan, tile_data, false)
    }

    /// As [`Self::decode_plan`], but every tile is decoded for its symbol
    /// layers alone.
    ///
    /// For passes that only place labels: a street-zoom tile is mostly road
    /// geometry by weight, and a label pass that decodes all of it throws
    /// nearly all of that work away. The GPU path pays this twice -- once to
    /// tessellate and once to label -- and this is what stops the second
    /// decode costing what the first did.
    fn decode_plan_labels(&self, plan: &TilePlan, tile_data: &[Option<&[u8]>]) -> Vec<DecodedTile> {
        self.decode_plan_inner(plan, tile_data, true)
    }

    fn decode_plan_inner(
        &self,
        plan: &TilePlan,
        tile_data: &[Option<&[u8]>],
        labels_only_everywhere: bool,
    ) -> Vec<DecodedTile> {
        let mut decoded = Vec::with_capacity(plan.requests.len());
        // Worked out once: a neighbour is decoded for its labels alone.
        let symbol_layers = if labels_only_everywhere || plan.requests.iter().any(|r| r.labels_only)
        {
            self.style.symbol_source_layers(plan.zoom_hint())
        } else {
            Default::default()
        };
        for (request, data) in plan.requests.iter().zip(tile_data.iter().chain(
            // Tolerate a short array rather than failing the whole tile.
            std::iter::repeat(&None),
        )) {
            let Some(bytes) = data else { continue };
            if bytes.is_empty() {
                continue;
            }
            // A corrupt tile from one source must not blank the whole tile;
            // skip it and draw whatever else arrived.
            let tile = if request.labels_only || labels_only_everywhere {
                let key = (request.source_id.clone(), request.z, request.x, request.y);
                let Some(tile) = self.label_tiles.get_or_decode(key, || {
                    let wanted = symbol_layers
                        .get(&request.source_id)
                        .cloned()
                        .unwrap_or_default();
                    mvt::decode_only(bytes, &wanted).ok()
                }) else {
                    continue;
                };
                tile
            } else {
                // Cached like the label decode above, and for the same reason
                // magnified: every child of a source tile decodes the whole of
                // it, so a tile drawn two levels down is decoded sixteen times
                // for sixteen tiles that then each draw a sixteenth of it.
                // ArcGIS's 3D view asks for around 120 tiles to fill an iPad,
                // and they come from a handful of ancestors.
                let key = (request.source_id.clone(), request.z, request.x, request.y);
                let Some(tile) = self
                    .source_tiles
                    .get_or_decode(key, || mvt::decode(bytes).ok())
                else {
                    continue;
                };
                tile
            };
            decoded.push(DecodedTile {
                source_id: request.source_id.clone(),
                tile,
                scale: request.scale,
                offset_x: request.offset_x,
                offset_y: request.offset_y,
                labels_only: request.labels_only,
            });
        }
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Style exercising every drawable layer type against `fixtures::sample_tile`.
    fn test_style() -> Style {
        Style::from_json(&json!({
            "version": 8,
            "sources": {
                "src": {
                    "type": "vector",
                    "tiles": ["https://example.com/{z}/{x}/{y}.pbf"],
                    "minzoom": 0,
                    "maxzoom": 14
                }
            },
            "layers": [
                { "id": "bg", "type": "background",
                  "paint": { "background-color": "#ffffff" } },
                { "id": "water", "type": "fill", "source": "src", "source-layer": "water",
                  "paint": { "fill-color": "#0000ff" } },
                { "id": "motorway", "type": "line", "source": "src", "source-layer": "roads",
                  "filter": ["==", "class", "motorway"],
                  "paint": { "line-color": "#ff0000", "line-width": 20 } },
                { "id": "poi", "type": "circle", "source": "src", "source-layer": "poi",
                  "paint": { "circle-color": "#00ff00", "circle-radius": 30 } },
                { "id": "labels", "type": "symbol", "source": "src", "source-layer": "poi" }
            ]
        }))
        .unwrap()
    }

    /// The two rules the display size sets, and what they were before it
    /// existed: a tile displayed at 512 dp reads the style at its own level
    /// and draws one style unit per pixel.
    #[test]
    fn display_size_sets_the_style_zoom_and_the_paint_scale() {
        let default = Renderer::new(MINIMAL_STYLE).expect("style");
        assert_eq!(default.display_tile_size(), 512);
        assert_eq!(default.style_zoom(12), 12.0);
        assert_eq!(default.paint_scale(512), 1.0);
        // The label pass asks for twice the pixels and is scaled back down.
        assert_eq!(default.paint_scale(1024), 2.0);

        // Half the dp is half the ground per tile, so the level that fills it
        // is one deeper -- and the style has to be read one zoom shallower for
        // the same view. ArcGIS's SceneView is the case this exists for.
        let small = Renderer::new(MINIMAL_STYLE)
            .expect("style")
            .with_display_tile_size(256);
        assert_eq!(small.style_zoom(12), 11.0);
        assert_eq!(small.paint_scale(256), 1.0);
        assert_eq!(small.paint_scale(512), 2.0);

        // Whatever the size, a tile drawn at its own dp draws style units at
        // face value. Getting this wrong is what made every label half height.
        for dp in [256u32, 512, 1024] {
            let renderer = Renderer::new(MINIMAL_STYLE)
                .expect("style")
                .with_display_tile_size(dp);
            assert_eq!(renderer.paint_scale(dp), 1.0, "dp={dp}");
        }
    }

    /// A 256 dp host is shown the level above's map, so it has to be drawn
    /// from the level above's data too. Getting this wrong is invisible in the
    /// sizes and obvious in the content: at zoom 6.5 the z=6 tile carries the
    /// 新潟市 label and z=7 does not, so the two hosts drew different maps.
    #[test]
    fn a_smaller_display_sources_one_level_shallower() {
        let style = r#"{
            "version": 8,
            "sources": {
                "s": { "type": "vector", "tiles": ["https://example.test/{z}/{x}/{y}.pbf"], "maxzoom": 14 }
            },
            "layers": [
                { "id": "l", "type": "line", "source": "s", "source-layer": "roads" }
            ]
        }"#;
        let at512 = Renderer::new(style).expect("style");
        assert_eq!(at512.source_zoom_offset(), 0);
        let urls: Vec<_> = at512
            .plan(7, 113, 50)
            .requests
            .iter()
            .map(|r| r.url.clone())
            .collect();
        assert!(
            urls[0].contains("/7/113/50"),
            "512 dp draws its own level: {urls:?}"
        );

        let at256 = Renderer::new(style)
            .expect("style")
            .with_display_tile_size(256);
        assert_eq!(at256.source_zoom_offset(), 1);
        let request = &at256.plan(7, 113, 50).requests[0];
        assert!(
            request.url.contains("/6/56/25"),
            "256 dp draws the parent: {}",
            request.url
        );
        // Magnified, and placed in the quadrant the tile came from.
        assert_eq!(request.scale, 2.0);
        assert_eq!(request.offset_x, 0.5);
        assert_eq!(request.offset_y, 0.0);
    }

    #[test]
    fn source_detail_override_matches_parent_style_and_is_thread_local() {
        let renderer = Renderer::new(r#"{"version":8,"sources":{},"layers":[]}"#)
            .unwrap().with_display_tile_size(256);
        let style_zoom = renderer.style_zoom(8);
        let paint_scale = renderer.paint_scale(768);
        let previous = set_thread_source_zoom_offset(1);
        assert_eq!(renderer.source_zoom_offset(), 2);
        assert_eq!(renderer.style_zoom(8), style_zoom - 1.0);
        assert_eq!(renderer.paint_scale(768), paint_scale * 2.0);
        std::thread::spawn(|| {
            let other = Renderer::new(r#"{"version":8,"sources":{},"layers":[]}"#)
                .unwrap().with_display_tile_size(256);
            assert_eq!(other.source_zoom_offset(), 1);
        }).join().unwrap();
        assert_eq!(set_thread_source_zoom_offset(previous), 1);
        assert_eq!(renderer.source_zoom_offset(), 1);
        assert_eq!(renderer.style_zoom(8), style_zoom);
        assert_eq!(renderer.paint_scale(768), paint_scale);
    }

    #[test]
    fn rounded_target_is_a_crop_of_the_canonical_vector_tile() {
        let style = r##"{"version":8,"sources":{"s":{"type":"vector","tiles":["https://tiles.test/{z}/{x}/{y}"]}},
            "layers":[{"id":"road","type":"line","source":"s","source-layer":"roads",
            "maxzoom":6.5,"paint":{"line-color":"#ff0000","line-width":["interpolate",["linear"],["zoom"],6,4,7,20]}}]}"##;
        let bytes = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "roads".into(), extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Line,
                points: vec![(0, 512), (4096, 512)], props: vec![],
            }],
        }]);
        let reference = Renderer::new(style).unwrap();
        let (parent, _) = reference.render_pixmap(6, 0, 0, 1024, &[Some(&bytes)]).unwrap();
        let target = Renderer::new(style).unwrap().with_display_tile_size(256);
        let previous = set_thread_source_zoom_offset(1);
        let child = target.render_pixmap(8, 0, 0, 256, &[Some(&bytes)]).unwrap().0;
        set_thread_source_zoom_offset(previous);
        let expected = parent.clone_rect(tiny_skia::IntRect::from_xywh(0, 0, 256, 256).unwrap()).unwrap();
        assert!(expected.pixels().iter().any(|p| p.alpha() > 0));
        assert_eq!(child.data(), expected.data(), "style visibility and line size must match the parent crop");
        #[cfg(feature = "tessellate")]
        {
            let previous = set_thread_source_zoom_offset(1);
            let packed = target.tessellate_packed(8, 0, 0, 256, &[Some(&bytes)]).unwrap();
            set_thread_source_zoom_offset(previous);
            let vertices = &packed[13 + packed[6] as usize * 2..];
            assert!(!vertices.is_empty());
            let ys: Vec<_> = vertices.chunks_exact(tessellate::VERTEX_STRIDE).map(|v| v[1]).collect();
            let low = ys.iter().copied().fold(f32::INFINITY, f32::min);
            let high = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            assert!(((high - low) * 256.0 / packed[0] - 8.0).abs() < 0.01,
                "GPU line width must match the CPU parent's eight pixels");
        }
    }

    #[test]
    fn rounded_target_labels_match_the_parent_crop() {
        let style = serde_json::json!({
            "version":8, "glyphs":"https://tiles.test/{fontstack}/{range}.pbf",
            "sources":{"s":{"type":"vector","tiles":["https://tiles.test/{z}/{x}/{y}"]}},
            "layers":[{"id":"label","type":"symbol","source":"s","source-layer":"place", "maxzoom":6.5,
                "layout":{"text-field":"{name}","text-font":["F"],
                    "text-size":["interpolate",["linear"],["zoom"],6,20,7,40]}}]
        }).to_string();
        let bytes = fixtures::encode_tile(&[fixtures::LayerSpec {
            name:"place".into(), extent:4096,
            features:vec![fixtures::FeatureSpec {
                geom:fixtures::Geom::Point,points:vec![(512,512)],props:vec![("name".into(),"A".into())],
            }],
        }]);
        let reference = Renderer::new(&style).unwrap();
        let target = Renderer::new(&style).unwrap().with_display_tile_size(256);
        let glyphs = glyph_pbf("F", &[0x41]);
        reference.add_glyphs(&glyphs).unwrap();
        target.add_glyphs(&glyphs).unwrap();
        let (parent, count) = reference.render_labels_rgba(6, 0, 0, 1024, &[Some(&bytes)]).unwrap();
        assert!(count > 0);
        let previous = set_thread_source_zoom_offset(1);
        let child = target.render_labels_rgba(8, 0, 0, 256, &[Some(&bytes)]).unwrap().0;
        set_thread_source_zoom_offset(previous);
        let expected: Vec<u8> = (0..256).flat_map(|row| parent[row * 1024 * 4..row * 1024 * 4 + 256 * 4].iter().copied()).collect();
        assert_eq!(child, expected, "glyph sizes and placement must match the parent crop");
    }

    /// A label still lands when the tile is drawn from its parent's data.
    ///
    /// Sourcing a level shallower is the same magnification the renderer does
    /// past a source's maxzoom, and the label pass has to follow the request's
    /// scale and offset like the geometry does. The geometry path had a test
    /// for that and the label path did not.
    #[test]
    fn labels_survive_being_sourced_from_the_parent() {
        let style = Style::parse(
            &serde_json::json!({
                "version": 8,
                "glyphs": "https://example.test/{fontstack}/{range}.pbf",
                "sources": { "s": { "type": "vector", "tiles": ["https://example.test/{z}/{x}/{y}.pbf"] } },
                "layers": [{
                    "id": "labels",
                    "type": "symbol",
                    "source": "s",
                    "source-layer": "place",
                    "layout": { "text-field": "{name}", "text-font": ["F"], "text-size": 20 },
                    "paint": { "text-color": "#000000" }
                }]
            })
            .to_string(),
        )
        .unwrap();
        let renderer = Renderer::from_style(style).with_display_tile_size(256);
        renderer.add_glyphs(&glyph_pbf("F", &[0x41])).unwrap();

        // A point in the parent's north-west quadrant, which is the child
        // tile (z+1, 2x, 2y) the plan will magnify into.
        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "place".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(1024, 1024)],
                props: vec![("name".into(), "A".into())],
            }],
        }]);

        let plan = renderer.plan(11, 1024, 600);
        assert_eq!(plan.requests[0].z, 10, "sources the parent: {plan:?}");
        let placed = renderer
            .render_labels_rgba(11, 1024, 600, 256, &[Some(&tile)])
            .expect("draws a label tile")
            .1;
        assert!(placed > 0, "the parent's label was lost when magnified");
    }

    const MINIMAL_STYLE: &str = r#"{"version":8,"sources":{},"layers":[]}"#;

    fn render_sample(tile_size: u32) -> tiny_skia::Pixmap {
        let renderer = Renderer::from_style(test_style());
        let data = fixtures::sample_tile();
        renderer
            .render_pixmap(10, 0, 0, tile_size, &[Some(data.as_slice())])
            .expect("render succeeds")
            .0
    }

    fn pixel(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> (u8, u8, u8, u8) {
        let p = pixmap.pixel(x, y).expect("in bounds");
        // Pixmap stores premultiplied alpha; demultiply for comparison.
        let c = p.demultiply();
        (c.red(), c.green(), c.blue(), c.alpha())
    }

    #[test]
    fn draws_each_supported_layer_type() {
        let pixmap = render_sample(512);

        // Background paints everywhere; the right half stays white where no
        // other layer covers it.
        let (r, g, b, a) = pixel(&pixmap, 400, 480);
        assert_eq!((r, g, b, a), (255, 255, 255, 255), "background");

        // The water polygon covers the left half of the tile.
        let (r, g, b, _) = pixel(&pixmap, 100, 100);
        assert!(b > 200 && r < 50, "water fill, got ({r},{g},{b})");

        // The motorway line runs down the middle in red.
        let (r, g, b, _) = pixel(&pixmap, 256, 400);
        assert!(r > 200 && g < 60 && b < 60, "road line, got ({r},{g},{b})");

        // The POI circle sits at 3/4 across, 1/4 down.
        let (r, g, b, _) = pixel(&pixmap, 384, 128);
        assert!(g > 200 && r < 60, "poi circle, got ({r},{g},{b})");
    }

    #[test]
    fn filters_exclude_non_matching_features() {
        // The style only draws `class=motorway`; the service road at y=3000
        // (tile-local) must not appear.
        let pixmap = render_sample(512);
        let y = (3000.0 / 4096.0 * 512.0) as u32;
        // Sample on the right half, away from water and the motorway.
        let (r, g, b, _) = pixel(&pixmap, 450, y);
        assert_eq!(
            (r, g, b),
            (255, 255, 255),
            "service road must be filtered out"
        );
    }

    #[test]
    fn tile_size_scales_the_output_and_paint_widths() {
        let small = render_sample(256);
        let large = render_sample(512);
        assert_eq!(small.width(), 256);
        assert_eq!(large.width(), 512);

        // The water/land boundary stays at the halfway point in both.
        let (_, _, b_small, _) = pixel(&small, 50, 50);
        let (_, _, b_large, _) = pixel(&large, 100, 100);
        assert!(b_small > 200 && b_large > 200);
    }

    #[test]
    fn missing_and_corrupt_tiles_still_render_the_background() {
        let renderer = Renderer::from_style(test_style());

        let missing = renderer
            .render_pixmap(10, 0, 0, 256, &[None])
            .expect("missing data is not an error")
            .0;
        assert_eq!(pixel(&missing, 128, 128), (255, 255, 255, 255));

        let corrupt = renderer
            .render_pixmap(10, 0, 0, 256, &[Some(&[0xff, 0xff, 0xff, 0xff])])
            .expect("corrupt data is not an error")
            .0;
        assert_eq!(pixel(&corrupt, 128, 128), (255, 255, 255, 255));

        // An empty positional array is tolerated too.
        assert!(renderer.render_pixmap(10, 0, 0, 256, &[]).is_ok());
    }

    #[test]
    fn encodes_a_decodable_png() {
        let renderer = Renderer::from_style(test_style());
        let data = fixtures::sample_tile();
        let png = renderer
            .render(10, 0, 0, 256, &[Some(data.as_slice())])
            .expect("png");
        assert_eq!(&png[1..4], b"PNG");

        let decoded = tiny_skia::Pixmap::decode_png(&png).expect("round trip");
        assert_eq!(decoded.width(), 256);
        assert_eq!(decoded.height(), 256);
    }

    #[test]
    /// Four children of one source tile, drawn for a 256 dp host, triangulate
    /// that source once and cut the rest.
    #[cfg(feature = "tessellate")]
    #[test]
    fn magnified_children_share_one_triangulation() {
        let renderer = Renderer::from_style(test_style()).with_display_tile_size(256);
        let bytes = fixtures::sample_tile();
        let mut lengths = Vec::new();
        for (x, y) in [(0u32, 0u32), (1, 0), (0, 1), (1, 1)] {
            let plan = renderer.plan(1, x, y);
            let data: Vec<Option<&[u8]>> = plan
                .requests
                .iter()
                .map(|r| {
                    if r.labels_only {
                        None
                    } else {
                        Some(bytes.as_slice())
                    }
                })
                .collect();
            let packed = renderer
                .tessellate_packed(1, x, y, 256, &data)
                .expect("packed");
            lengths.push(packed.len());
        }
        assert!(
            lengths.iter().all(|&n| n > 13),
            "children drew nothing: {lengths:?}"
        );
        let cached = renderer.tessellations.read().unwrap().len();
        assert_eq!(cached, 1, "one source tile, one triangulation");
    }

    fn set_style_recolors_without_new_tile_data() {
        let mut renderer = Renderer::from_style(test_style());
        let data = fixtures::sample_tile();

        let before = renderer
            .render_pixmap(10, 0, 0, 256, &[Some(data.as_slice())])
            .unwrap()
            .0;
        assert_eq!(pixel(&before, 220, 230), (255, 255, 255, 255), "background");

        let recolored = serde_json::to_string(&json!({
            "version": 8,
            "sources": {
                "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"],
                         "minzoom": 0, "maxzoom": 14 }
            },
            "layers": [
                { "id": "bg", "type": "background",
                  "paint": { "background-color": "#ff0000" } }
            ]
        }))
        .unwrap();
        renderer.set_style(&recolored).expect("restyle");

        // Same bytes in, different pixels out.
        let after = renderer
            .render_pixmap(10, 0, 0, 256, &[Some(data.as_slice())])
            .unwrap()
            .0;
        let (r, g, b, _) = pixel(&after, 220, 230);
        assert!(
            r > 200 && g < 50 && b < 50,
            "expected red, got ({r},{g},{b})"
        );
    }

    #[test]
    fn set_style_rejects_a_broken_style_and_keeps_the_old_one() {
        let mut renderer = Renderer::from_style(test_style());
        assert!(renderer.set_style("{ not json").is_err());
        // The previous style must still render.
        let data = fixtures::sample_tile();
        let pixmap = renderer
            .render_pixmap(10, 0, 0, 256, &[Some(data.as_slice())])
            .unwrap()
            .0;
        assert_eq!(pixel(&pixmap, 220, 230), (255, 255, 255, 255));
    }

    /// Renders from a tile built by hand, with no decoder anywhere in the call
    /// path. This is what makes a second wire format (MapLibre Tile) a matter
    /// of adding a decoder rather than touching the renderer: if this compiles
    /// and draws, nothing downstream of `model` knows what MVT is.
    #[test]
    fn renders_from_a_hand_built_tile_without_any_decoder() {
        use model::{Feature, GeomType, Layer, Tile, Value};

        // A square covering the left half of the tile, tagged class=ocean so
        // the test style's filter accepts it.
        let layer = Layer::from_tables(
            "water".into(),
            4096,
            vec!["class".into()],
            vec![Value::String("ocean".into())],
            vec![Feature::new(
                Some(7),
                GeomType::Polygon,
                vec![vec![
                    [0.0, 0.0],
                    [2048.0, 0.0],
                    [2048.0, 4096.0],
                    [0.0, 4096.0],
                ]],
                vec![0, 0],
            )],
        );

        let decoded = vec![DecodedTile {
            source_id: "src".into(),
            tile: std::sync::Arc::new(Tile {
                layers: vec![layer],
            }),
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,

            labels_only: false,
        }];

        let (pixmap, stats) = raster::render(
            &test_style(),
            10.0,
            512,
            raster::REFERENCE_TILE_SIZE,
            &decoded,
        )
        .expect("render");
        assert_eq!(stats.features_drawn, 1);

        let (r, g, b, _) = pixel(&pixmap, 100, 100);
        assert!(b > 200 && r < 50, "water fill, got ({r},{g},{b})");
        // The right half is background only.
        assert_eq!(pixel(&pixmap, 400, 480), (255, 255, 255, 255));
    }

    #[test]
    fn reports_unsupported_layers_rather_than_failing() {
        let renderer = Renderer::from_style(test_style());
        // symbol left this list when labels started being drawn; hillshade
        // stands in for the types that are still parsed and skipped.
        assert!(renderer.unsupported_layer_types().is_empty());
    }

    /// A style with labels has to say which glyph files it needs, and the
    /// list has to shrink as they arrive. Getting this wrong is not visible:
    /// asking for nothing renders an unlabelled map, and asking for everything
    /// is 82 requests per CJK font.
    #[test]
    fn asks_for_the_glyph_ranges_its_labels_need() {
        let style = Style::from_json(&json!({
            "version": 8,
            "glyphs": "https://example.com/fonts/{fontstack}/{range}.pbf",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [{
                "id": "labels", "type": "symbol", "source": "src", "source-layer": "place",
                "layout": { "text-field": "{name}", "text-font": ["Noto Sans Regular"] }
            }]
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);

        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "place".into(),
            extent: 4096,
            // Latin lives in range 0; 中 (U+4E2D) in range 78.
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(2048, 2048)],
                props: vec![("name".into(), "A中".into())],
            }],
        }]);

        let needed = renderer.needed_glyphs(10, 512, 300, &[Some(&tile)]);
        let ranges: Vec<u32> = needed.iter().map(|r| r.range_start).collect();
        assert_eq!(ranges, vec![0, 78 * 256]);
        assert_eq!(
            needed[1].url(renderer.glyphs_url_template().unwrap()),
            "https://example.com/fonts/Noto Sans Regular/19968-20223.pbf"
        );

        // Once a range is in, it is not asked for again.
        renderer
            .add_glyphs(&glyph_pbf("Noto Sans Regular", &[0x41]))
            .expect("glyphs decode");
        let ranges: Vec<u32> = renderer
            .needed_glyphs(10, 512, 300, &[Some(&tile)])
            .iter()
            .map(|r| r.range_start)
            .collect();
        assert_eq!(ranges, vec![78 * 256]);
    }

    /// A patterned fill has to be drawn with an image repeated across it,
    /// which the flat-coloured GPU path cannot do -- so the tile says so.
    #[test]
    fn asks_for_the_cpu_only_where_a_pattern_is_painted() {
        let style = Style::from_json(&json!({
            "version": 8,
            "sprite": "https://example.com/sprite",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [
                { "id": "plain", "type": "fill", "source": "src", "source-layer": "a",
                  "paint": { "fill-color": "#ffffff" } },
                { "id": "hatched", "type": "fill", "source": "src", "source-layer": "b",
                  "minzoom": 12,
                  "paint": { "fill-pattern": "hatch" } }
            ]
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);

        let with_pattern_data = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "b".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Polygon,
                points: vec![(0, 0), (10, 0), (10, 10), (0, 10), (0, 0)],
                props: vec![],
            }],
        }]);
        let without = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "a".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Polygon,
                points: vec![(0, 0), (10, 0), (10, 10), (0, 10), (0, 0)],
                props: vec![],
            }],
        }]);

        assert!(
            !renderer.needs_cpu(10, &[Some(&with_pattern_data)]),
            "the pattern layer is not on at this zoom"
        );
        assert!(
            renderer.needs_cpu(13, &[Some(&with_pattern_data)]),
            "the tile carries the layer the pattern paints"
        );
        assert!(
            !renderer.needs_cpu(13, &[Some(&without)]),
            "no such layer in this tile, so no reason to be slow"
        );
    }

    #[test]
    fn complex_visible_polygons_use_the_scanline_renderer() {
        let points: Vec<_> = (0..16_385).map(|i| {
            let angle = i as f64 * std::f64::consts::TAU / 16_385.0;
            ((angle.cos() * 1_000_000.0) as i32, (angle.sin() * 1_000_000.0) as i32)
        }).collect();
        let bytes = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "land".into(), extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Polygon, points,
                props: vec![("kind".into(), "forest".into())],
            }],
        }]);
        let style = Style::from_json(&serde_json::json!({"version":8,
            "sources":{"src":{"type":"vector","tiles":["https://t/{z}/{x}/{y}.pbf"]}},
            "layers":[{"id":"forest","type":"fill","source":"src","source-layer":"land",
                "minzoom":12,"filter":["==","kind","forest"],"paint":{"fill-color":"#00ff00"}}]})).unwrap();
        let renderer = Renderer::from_style(style.clone());
        assert!(renderer.needs_cpu(13, &[Some(&bytes)]));
        assert!(!renderer.needs_cpu(10, &[Some(&bytes)]), "not visible at this zoom");
        let mut hidden = style.clone();
        hidden.layers[0].layout.insert("visibility".into(), serde_json::json!("none"));
        assert!(!Renderer::from_style(hidden).needs_cpu(13, &[Some(&bytes)]));
        let mut unmatched = style;
        unmatched.layers[0].filter = Some(serde_json::json!(["==","kind","water"]));
        assert!(!Renderer::from_style(unmatched).needs_cpu(13, &[Some(&bytes)]), "unmatched geometry must not force CPU");
    }

    /// A patterned fill draws the sheet's icon rather than the flat colour
    /// underneath it.
    #[test]
    fn fills_a_polygon_with_the_pattern_it_names() {
        let style = Style::from_json(&json!({
            "version": 8,
            "sprite": "https://example.com/sprite",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [
                { "id": "bg", "type": "background", "paint": { "background-color": "#ffffff" } },
                { "id": "site", "type": "fill", "source": "src", "source-layer": "poly",
                  "paint": { "fill-color": "#ffffff", "fill-pattern": "hatch" } }
            ]
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);

        // A two-pixel pattern: one red, one white.
        let mut sheet = tiny_skia::Pixmap::new(2, 1).expect("pixmap");
        sheet.pixels_mut()[0] = tiny_skia::ColorU8::from_rgba(255, 0, 0, 255).premultiply();
        sheet.pixels_mut()[1] = tiny_skia::ColorU8::from_rgba(255, 255, 255, 255).premultiply();
        renderer
            .add_sprite(
                r#"{"hatch": {"x": 0, "y": 0, "width": 2, "height": 1, "pixelRatio": 1}}"#,
                &sheet.encode_png().expect("encode"),
            )
            .expect("sheet loads");

        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "poly".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Polygon,
                points: vec![(0, 0), (4096, 0), (4096, 4096), (0, 4096), (0, 0)],
                props: vec![],
            }],
        }]);

        // At 512 the pattern draws at its own size, so the stripes are whole
        // pixels rather than an average of two.
        let (pixmap, _) = renderer
            .render_pixmap(10, 512, 300, 512, &[Some(&tile)])
            .expect("renders");
        let red = pixmap
            .pixels()
            .iter()
            .filter(|p| p.red() > 200 && p.green() < 60)
            .count();
        assert!(
            red > 1000,
            "expected the pattern's red stripes, got {red} pixels"
        );
    }

    /// The sprite pair is derived from one URL, and a style that asks for a
    /// dense sheet must not be handed the plain one.
    #[test]
    fn names_both_halves_of_the_sprite_pair() {
        let style = Style::from_json(&json!({
            "version": 8,
            "sprite": "https://example.com/sprites/basic",
            "sources": {},
            "layers": []
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);

        let plain = renderer.sprite_urls(1).expect("a sprite");
        assert_eq!(plain.json_url, "https://example.com/sprites/basic.json");
        assert_eq!(plain.png_url, "https://example.com/sprites/basic.png");

        let dense = renderer.sprite_urls(2).expect("a sprite");
        assert_eq!(dense.json_url, "https://example.com/sprites/basic@2x.json");
        assert_eq!(dense.png_url, "https://example.com/sprites/basic@2x.png");
    }

    #[test]
    fn asks_for_no_sprite_when_the_style_names_none() {
        let style = Style::from_json(&json!({
            "version": 8, "sources": {}, "layers": []
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);
        assert!(renderer.sprite_urls(1).is_none());
        assert!(!renderer.needs_sprite(), "nothing to wait for");
    }

    /// An icon is a symbol with no text, and it has to draw on its own --
    /// a POI layer that names only `icon-image` is the common case.
    #[test]
    fn draws_icons_once_the_sheet_is_supplied() {
        let style = Style::from_json(&json!({
            "version": 8,
            "sprite": "https://example.com/sprite",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [
                { "id": "bg", "type": "background", "paint": { "background-color": "#ffffff" } },
                {
                    "id": "pois", "type": "symbol", "source": "src", "source-layer": "poi",
                    "layout": { "icon-image": "{kind}", "icon-size": 4 }
                }
            ]
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);
        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "poi".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(2048, 2048)],
                props: vec![("kind".into(), "pin".into())],
            }],
        }]);

        let ink = |renderer: &Renderer| {
            let (pixmap, _) = renderer
                .render_pixmap(10, 512, 300, 256, &[Some(&tile)])
                .expect("renders");
            pixmap
                .pixels()
                .iter()
                .filter(|p| p.red() < 200 || p.green() < 200 || p.blue() < 200)
                .count()
        };

        assert!(renderer.needs_sprite(), "the style names a sprite");
        assert_eq!(ink(&renderer), 0, "no sheet, no icons");

        let mut sheet = tiny_skia::Pixmap::new(4, 4).expect("pixmap");
        for slot in sheet.pixels_mut().iter_mut() {
            *slot = tiny_skia::ColorU8::from_rgba(0, 0, 0, 255).premultiply();
        }
        renderer
            .add_sprite(
                r#"{"pin": {"x": 0, "y": 0, "width": 4, "height": 4, "pixelRatio": 1}}"#,
                &sheet.encode_png().expect("encode"),
            )
            .expect("sheet loads");

        assert!(!renderer.needs_sprite());
        assert!(ink(&renderer) > 0, "the icon draws once the sheet is in");
    }

    /// Labels only appear once glyphs arrive; before that the rest of the tile
    /// still has to draw.
    #[test]
    fn draws_labels_only_once_glyphs_are_supplied() {
        let style = Style::from_json(&json!({
            "version": 8,
            "glyphs": "https://example.com/{fontstack}/{range}.pbf",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [
                { "id": "bg", "type": "background", "paint": { "background-color": "#ffffff" } },
                {
                    "id": "labels", "type": "symbol", "source": "src", "source-layer": "place",
                    "layout": { "text-field": "{name}", "text-font": ["F"], "text-size": 40 },
                    "paint": { "text-color": "#000000" }
                }
            ]
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);
        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "place".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(2048, 2048)],
                props: vec![("name".into(), "A".into())],
            }],
        }]);

        let ink = |renderer: &Renderer| {
            let (pixmap, _) = renderer
                .render_pixmap(10, 512, 300, 256, &[Some(&tile)])
                .expect("renders");
            pixmap
                .pixels()
                .iter()
                .filter(|p| p.red() < 200 || p.green() < 200 || p.blue() < 200)
                .count()
        };

        assert_eq!(ink(&renderer), 0, "no glyphs, no labels");
        renderer.add_glyphs(&glyph_pbf("F", &[0x41])).unwrap();
        assert!(ink(&renderer) > 0, "the label draws once its glyphs are in");
    }

    /// A glyph server may name its font differently inside the PBF than the
    /// style does: the Protomaps fonts answer `Noto Sans Regular` with a
    /// stack called `Sans Regular`. Filed by URL, the glyphs are found under
    /// the name the style asked for, as MapLibre finds them.
    #[test]
    fn files_glyphs_under_the_font_the_url_asked_for() {
        let style = Style::from_json(&json!({
            "version": 8,
            "glyphs": "https://example.com/fonts/{fontstack}/{range}.pbf",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [
                { "id": "bg", "type": "background", "paint": { "background-color": "#ffffff" } },
                {
                    "id": "labels", "type": "symbol", "source": "src", "source-layer": "place",
                    "layout": { "text-field": "{name}", "text-font": ["Noto Sans Regular"], "text-size": 40 },
                    "paint": { "text-color": "#000000" }
                }
            ]
        }))
        .unwrap();
        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "place".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(2048, 2048)],
                props: vec![("name".into(), "A".into())],
            }],
        }]);
        let ink = |renderer: &Renderer| {
            let (pixmap, _) = renderer
                .render_pixmap(10, 512, 300, 256, &[Some(&tile)])
                .expect("renders");
            pixmap
                .pixels()
                .iter()
                .filter(|p| p.red() < 200 || p.green() < 200 || p.blue() < 200)
                .count()
        };

        // The inner name alone: what add_glyphs did, and why labels vanished.
        let by_inner_name = Renderer::from_style(style.clone());
        by_inner_name
            .add_glyphs(&glyph_pbf("Sans Regular", &[0x41]))
            .unwrap();
        assert_eq!(ink(&by_inner_name), 0, "filed under the wrong name");

        for url in [
            "https://example.com/fonts/Noto Sans Regular/0-255.pbf",
            "https://example.com/fonts/Noto%20Sans%20Regular/0-255.pbf",
        ] {
            let renderer = Renderer::from_style(style.clone());
            let needed = renderer.needed_glyphs(10, 512, 300, &[Some(&tile)]);
            assert_eq!(needed.len(), 1);
            renderer
                .add_glyphs_for_url(url, &glyph_pbf("Sans Regular", &[0x41]))
                .unwrap();
            assert!(ink(&renderer) > 0, "drawn with the glyphs fetched from {url}");
            assert!(
                renderer.needed_glyphs(10, 512, 300, &[Some(&tile)]).is_empty(),
                "and not asked for again"
            );
        }
    }

    #[test]
    fn reads_the_fontstack_back_out_of_a_glyph_url() {
        let t = "https://h/fonts/{fontstack}/{range}.pbf";
        assert_eq!(
            fontstack_from_url(t, "https://h/fonts/Noto Sans Regular/0-255.pbf").as_deref(),
            Some("Noto Sans Regular")
        );
        assert_eq!(
            fontstack_from_url(t, "https://h/fonts/Noto%20Sans%20Bold/256-511.pbf").as_deref(),
            Some("Noto Sans Bold")
        );
        assert_eq!(
            fontstack_from_url(t, "https://h/fonts/A,B/0-255.pbf").as_deref(),
            Some("A,B")
        );
        assert_eq!(fontstack_from_url(t, "https://other/0-255.pbf"), None);
        let q = "https://h/glyphs?font={fontstack}&r={range}&key=k";
        assert_eq!(
            fontstack_from_url(q, "https://h/glyphs?font=Open Sans&r=0-255&key=k").as_deref(),
            Some("Open Sans")
        );
    }

    /// Builds a glyph pbf carrying a solid square for each codepoint.
    fn glyph_pbf(stack: &str, codes: &[u32]) -> Vec<u8> {
        fn varint(out: &mut Vec<u8>, mut v: u64) {
            loop {
                let b = (v & 0x7f) as u8;
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    return;
                }
                out.push(b | 0x80);
            }
        }
        fn tag(out: &mut Vec<u8>, field: u32, wire: u8) {
            varint(out, ((field as u64) << 3) | wire as u64);
        }
        fn num(out: &mut Vec<u8>, field: u32, v: u64) {
            tag(out, field, 0);
            varint(out, v);
        }
        fn bytes(out: &mut Vec<u8>, field: u32, v: &[u8]) {
            tag(out, field, 2);
            varint(out, v.len() as u64);
            out.extend_from_slice(v);
        }

        let (w, h) = (16u32, 16u32);
        let buffer = glyphs::BUFFER;
        let bw = w + 2 * buffer;
        let bh = h + 2 * buffer;
        let mut bitmap = vec![0u8; (bw * bh) as usize];
        for y in buffer..(buffer + h) {
            for x in buffer..(buffer + w) {
                bitmap[(y * bw + x) as usize] = 255;
            }
        }

        let mut stack_msg = Vec::new();
        bytes(&mut stack_msg, 1, stack.as_bytes());
        bytes(&mut stack_msg, 2, b"0-255");
        for code in codes {
            let mut g = Vec::new();
            num(&mut g, 1, *code as u64);
            bytes(&mut g, 2, &bitmap);
            num(&mut g, 3, w as u64);
            num(&mut g, 4, h as u64);
            num(&mut g, 5, 0);
            num(&mut g, 6, ((h as i32) << 1) as u64);
            num(&mut g, 7, (w + 2) as u64);
            bytes(&mut stack_msg, 3, &g);
        }
        let mut out = Vec::new();
        bytes(&mut out, 1, &stack_msg);
        out
    }

    /// The hosts render on a thread pool and add glyph ranges from whichever
    /// thread finished fetching. The first Android build crashed inside
    /// `add_glyphs` the moment two tiles wanted glyphs at once — a signature
    /// taking `&mut self` promised exclusivity that a raw handle cannot give.
    #[test]
    fn survives_concurrent_readers_and_a_writer() {
        use std::sync::Arc;

        let style = Style::from_json(&json!({
            "version": 8,
            "glyphs": "https://example.com/{fontstack}/{range}.pbf",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [{
                "id": "labels", "type": "symbol", "source": "src", "source-layer": "place",
                "layout": { "text-field": "{name}", "text-font": ["F"], "text-size": 20 },
                "paint": { "text-color": "#000000" }
            }]
        }))
        .unwrap();
        let renderer = Arc::new(Renderer::from_style(style));
        let tile = Arc::new(fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "place".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(2048, 2048)],
                props: vec![("name".into(), "AB".into())],
            }],
        }]));

        let mut threads = Vec::new();
        for t in 0..8 {
            let renderer = Arc::clone(&renderer);
            let tile = Arc::clone(&tile);
            threads.push(std::thread::spawn(move || {
                for _ in 0..20 {
                    if t % 2 == 0 {
                        renderer.add_glyphs(&glyph_pbf("F", &[0x41, 0x42])).unwrap();
                    } else {
                        renderer
                            .render_pixmap(10, 512, 300, 256, &[Some(&tile)])
                            .expect("renders");
                    }
                }
            }));
        }
        for t in threads {
            t.join().expect("no thread panicked");
        }
        assert!(renderer.has_glyphs());
    }

    /// The GPU path hands back pixels it drew without glyphs; the label pass
    /// has to composite onto them rather than replace them. Until this
    /// existed, a style with labels rendered on the GPU lost every one of them
    /// and reported nothing.
    #[test]
    fn draws_labels_over_pixels_someone_else_rasterised() {
        let style = Style::from_json(&json!({
            "version": 8,
            "glyphs": "https://example.com/{fontstack}/{range}.pbf",
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [{
                "id": "labels", "type": "symbol", "source": "src", "source-layer": "place",
                "layout": { "text-field": "{name}", "text-font": ["F"], "text-size": 40 },
                "paint": { "text-color": "#000000" }
            }]
        }))
        .unwrap();
        let renderer = Renderer::from_style(style);
        renderer.add_glyphs(&glyph_pbf("F", &[0x41])).unwrap();

        let tile = fixtures::encode_tile(&[fixtures::LayerSpec {
            name: "place".into(),
            extent: 4096,
            features: vec![fixtures::FeatureSpec {
                geom: fixtures::Geom::Point,
                points: vec![(2048, 2048)],
                props: vec![("name".into(), "A".into())],
            }],
        }]);

        // The standalone label route must be byte-for-byte identical to
        // compositing onto a caller-provided transparent buffer.
        let size = 128u32;
        let mut transparent = vec![0; (size * size * 4) as usize];
        let transparent_count = renderer
            .draw_labels_onto(10, 512, 300, size, &mut transparent, &[Some(&tile)])
            .expect("draws onto transparent pixels");
        let (direct, direct_count) = renderer
            .render_labels_rgba(10, 512, 300, size, &[Some(&tile)])
            .expect("draws a standalone label tile");
        assert_eq!(direct_count, transparent_count);
        assert_eq!(direct, transparent);

        // A field of opaque red, as the GPU would leave it.
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        for _ in 0..(size * size) {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
        }
        let placed = renderer
            .draw_labels_onto(10, 512, 300, size, &mut rgba, &[Some(&tile)])
            .expect("draws");
        assert_eq!(placed, 1);

        let centre = ((size / 2 * size + size / 2) * 4) as usize;
        assert!(rgba[centre] < 128, "the label darkened the middle");
        assert_eq!(
            &rgba[0..4],
            &[255, 0, 0, 255],
            "the corner is untouched red"
        );
    }

    #[test]
    fn refuses_an_rgba_buffer_of_the_wrong_size() {
        let renderer = Renderer::from_style(test_style());
        let mut rgba = vec![0u8; 10];
        assert!(renderer
            .draw_labels_onto(10, 512, 300, 256, &mut rgba, &[])
            .is_err());
    }

    #[test]
    fn rejects_absurd_tile_sizes() {
        let renderer = Renderer::from_style(test_style());
        assert!(renderer.render(10, 0, 0, 0, &[]).is_err());
        assert!(renderer.render(10, 0, 0, 100_000, &[]).is_err());
    }

    /// The tile fixture has one cafe at (3072, 1024) of 4096: three quarters
    /// east, a quarter down. Searching for it must find it, place it there,
    /// and report its properties; searching for something else must not.
    #[test]
    fn finds_features_by_text_layer_and_filter() {
        let renderer = Renderer::from_style(test_style());
        let tile = crate::fixtures::sample_tile();
        let tiles: Vec<Option<&[u8]>> = vec![Some(&tile)];

        let hits = renderer
            .query_features(0, 0, 0, &tiles, None, None, Some("CAFE"), 0)
            .expect("query");
        assert_eq!(hits.len(), 1, "{hits:?}");
        let cafe = &hits[0];
        assert_eq!(cafe.layer, "poi");
        assert_eq!(cafe.geom_type, model::GeomType::Point);
        assert_eq!(
            cafe.properties,
            vec![("class".to_string(), model::Value::String("cafe".into()))]
        );
        // Three quarters of the way east across the world, a quarter down.
        assert!((cafe.lon - 90.0).abs() < 1e-6, "lon {}", cafe.lon);
        assert!(cafe.lat > 60.0 && cafe.lat < 70.0, "lat {}", cafe.lat);

        // By layer alone.
        let roads = renderer
            .query_features(0, 0, 0, &tiles, Some("roads"), None, None, 0)
            .expect("query");
        assert_eq!(roads.len(), 2);
        assert!(roads
            .iter()
            .all(|h| h.geom_type == model::GeomType::LineString));

        // By filter expression.
        let motorway = renderer
            .query_features(
                0,
                0,
                0,
                &tiles,
                None,
                Some(r#"["==", ["get", "class"], "motorway"]"#),
                None,
                0,
            )
            .expect("query");
        assert_eq!(motorway.len(), 1);
        assert_eq!(motorway[0].layer, "roads");

        // No such thing.
        let none = renderer
            .query_features(0, 0, 0, &tiles, None, None, Some("bakery"), 0)
            .expect("query");
        assert!(none.is_empty());

        // A filter that is not JSON is an error, not everything.
        assert!(renderer
            .query_features(0, 0, 0, &tiles, None, Some("not json"), None, 0)
            .is_err());

        // And as JSON for the bindings.
        let json = renderer
            .query_features_json(0, 0, 0, &tiles, Some("poi"), None, None, 0)
            .expect("json");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parses");
        assert_eq!(parsed[0]["layer"], "poi");
        assert_eq!(parsed[0]["properties"]["class"], "cafe");
        assert_eq!(parsed[0]["geometry"], "Point");
    }

    /// A magnified ancestor reports only the quadrant the child shows.
    #[test]
    fn magnified_tiles_report_their_own_quadrant() {
        let renderer = Renderer::from_style(test_style());
        let tile = crate::fixtures::sample_tile();
        // z15 is past the source's maxzoom 14, so every z15 tile reads a z14
        // tile. Take the four children of z14 0/0 -- wait, the plan carries
        // the offsets; the cafe at (0.75, 0.25) of the ancestor sits in the
        // north-east child.
        let ne = renderer.plan(15, 1, 0);
        assert!(ne.requests[0].scale > 1.0);
        let tiles: Vec<Option<&[u8]>> = ne.requests.iter().map(|_| Some(tile.as_slice())).collect();
        let hits = renderer
            .query_features(15, 1, 0, &tiles, Some("poi"), None, None, 0)
            .expect("query");
        assert_eq!(hits.len(), 1, "north-east child holds the cafe");
        let sw = renderer.plan(15, 0, 1);
        let tiles: Vec<Option<&[u8]>> = sw.requests.iter().map(|_| Some(tile.as_slice())).collect();
        let hits = renderer
            .query_features(15, 0, 1, &tiles, Some("poi"), None, None, 0)
            .expect("query");
        assert!(hits.is_empty(), "south-west child does not: {hits:?}");
    }

    #[test]
    fn plan_matches_the_positional_render_contract() {
        let renderer = Renderer::from_style(test_style());
        let plan = renderer.plan(10, 512, 300);

        // The tile itself comes first, and the host feeds the bytes back in
        // this order.
        assert_eq!(plan.urls()[0], "https://example.com/10/512/300.pbf");
        assert!(!plan.requests[0].labels_only);

        // Then its eight neighbours, wanted only for labels that straddle an
        // edge. The style here has a symbol layer; one without would ask for
        // the tile alone.
        assert_eq!(plan.requests.len(), 9);
        assert!(plan.requests[1..].iter().all(|r| r.labels_only));
        assert!(plan.urls().contains(&"https://example.com/10/511/299.pbf"));
        assert!(plan.urls().contains(&"https://example.com/10/513/301.pbf"));
    }

    /// Neighbours are only worth fetching for labels, so a style that draws
    /// none must not pay for them.
    #[test]
    fn asks_for_no_neighbours_without_symbol_layers() {
        let style = Style::from_json(&json!({
            "version": 8,
            "sources": { "src": { "type": "vector", "tiles": ["https://example.com/{z}/{x}/{y}.pbf"] } },
            "layers": [
                { "id": "f", "type": "fill", "source": "src", "source-layer": "poly",
                  "paint": { "fill-color": "#ffffff" } }
            ]
        }))
        .unwrap();
        let plan = Renderer::from_style(style).plan(10, 512, 300);
        assert_eq!(plan.requests.len(), 1);
    }
}
