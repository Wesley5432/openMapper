//! The street as it really looks, from Mapillary's open street-level photos (`crate::mapillary`):
//!
//! * `street_photo`: the photo taken nearest a point of the map, looking the way asked, as a
//!   picture the agent sees; it compares it with `shot` and builds the street to match (lanes,
//!   widths, kerbs, trees, buildings) with the other tools;
//! * `street_features`: what Mapillary's detectors found in the place (traffic signs, traffic
//!   lights, street lights, crossings, benches, hydrants...), on the map's coordinates;
//! * `place_street_features`: those put on the map with the objects chosen for each kind.

use std::collections::BTreeMap;

use glam::DVec2;
use serde_json::{json, Value};

use super::{p2, Args, Out, Reply, Server};
use crate::doc::tile_of;
use crate::mapillary::{self, Category};

const ATTRIBUTION: &str = "Photos and detections © Mapillary contributors, CC-BY-SA 4.0";

/// A time in milliseconds since 1970 as its date.
fn date_of_ms(ms: i64) -> String {
    crate::gtfs::date_text(crate::gtfs::day_of(1970, 1, 1) + (ms / 86_400_000) as i32)
}

impl Server {
    /// `street_photo`: the photo nearest `at` (within `radius`, at most 50 m) looking the way of
    /// `heading`, as a picture.
    pub fn street_photo(&mut self, a: Args) -> Reply {
        let g = self.georef().ok_or("the map is not placed on the Earth: use `osm_import` with `lat` / `lon` first")?;
        let at = self.point(a.get("at").ok_or("`at` is needed: the point of the map to see")?)?;
        let heading = a.f64("heading");
        let radius = a.f64("radius").unwrap_or(30.0).clamp(5.0, 50.0);
        let (la, lo) = g.lat_lon(at);
        let photos = mapillary::photos_near(la, lo, radius)?;
        let dist = |p: &mapillary::Photo| (g.world(p.lat, p.lon) - at).length();
        let best = mapillary::best(&photos, heading, &dist).ok_or_else(|| format!("no Mapillary photo within {radius} m of that point: try a bigger `radius` (50 at most) or a point on a street people drove with a camera"))?.clone();
        let jpeg = mapillary::picture(&best)?;
        let img = image::load_from_memory(&jpeg).map_err(|e| format!("the photo: {e}"))?.to_rgb8();
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| e.to_string())?;
        let from = g.world(best.lat, best.lon);
        let others: Vec<Value> = photos.iter().filter(|p| p.id != best.id).take(8).map(|p| json!({ "id": p.id, "at": p2(g.world(p.lat, p.lon)), "heading": p.heading.round(), "pano": p.pano, "date": date_of_ms(p.captured_at) })).collect();
        let meta = json!({
            "id": best.id,
            "taken_from": p2(from),
            "metres_from_point": (dist(&best) * 10.0).round() / 10.0,
            "looking": best.heading.round(),
            "panorama": best.pano,
            "date": date_of_ms(best.captured_at),
            "page": format!("https://www.mapillary.com/app/?pKey={}", best.id),
            "other_photos_near": others,
            "hint": "compare with `shot` from `taken_from` looking `looking` (pitch ~5, distance ~1) and change the street to match",
            "attribution": ATTRIBUTION,
        });
        Ok(Out::Image { png, meta })
    }

    /// The detections in the box asked for (as `osm_download` takes it), those on the map's
    /// tiles, of the categories asked for, in world coordinates.
    fn detections(&self, a: Args) -> Result<Vec<(Category, String, DVec2, Option<f64>, String)>, String> {
        let g = self.georef().ok_or("the map is not placed on the Earth: use `osm_import` with `lat` / `lon` first")?;
        let b = self.osm_box(a)?;
        let wanted: Vec<Category> = a.strings("categories").iter().filter_map(|s| Category::of_name(s)).collect();
        let doc = self.doc()?;
        Ok(mapillary::features(b)?
            .into_iter()
            .filter(|f| wanted.is_empty() || wanted.contains(&f.category))
            .map(|f| (f.category, f.value, g.world(f.lat, f.lon), f.facing, f.last_seen))
            .filter(|f| doc.tiles.contains_key(&tile_of(f.2)))
            .collect())
    }

    /// `street_features`: what Mapillary found in the place, counted by kind and listed.
    pub fn street_features(&mut self, a: Args) -> Result<Value, String> {
        let found = self.detections(a)?;
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for f in &found {
            *counts.entry(f.0.name()).or_default() += 1;
        }
        let limit = a.usize("limit").unwrap_or(300).min(3000);
        let list: Vec<Value> = found.iter().take(limit).map(|f| json!({ "category": f.0.name(), "value": f.1, "at": p2(f.2), "facing": f.3.map(|x| x.round()), "last_seen": f.4 })).collect();
        Ok(json!({
            "count": found.len(),
            "by_category": counts,
            "features": list,
            "shown": list.len(),
            "next": "pick an object for each category in `catalogue`, then `place_street_features` {objects: {category: file}}",
            "attribution": ATTRIBUTION,
        }))
    }

    /// `place_street_features`: the detections of the categories given objects in `objects`
    /// put on the map with them (at the kerb of the nearest road unless `align_to_road` is
    /// false; one of a kind within `min_gap` metres of another left out).
    pub fn place_street_features(&mut self, a: Args) -> Result<Value, String> {
        let objects: BTreeMap<Category, String> = a
            .get("objects")
            .and_then(|o| o.as_object())
            .ok_or("`objects` is needed: {category: object file}, e.g. {\"stop_sign\": \"Sceneryobjects\\\\...\\\\stop.sco\"}")?
            .iter()
            .filter_map(|(k, v)| Some((Category::of_name(k)?, v.as_str()?.to_string())))
            .collect();
        if objects.is_empty() {
            return Err(format!("no category of `objects` is known: {}", Category::ALL.iter().map(|c| c.name()).collect::<Vec<_>>().join(", ")));
        }
        let found = self.detections(a)?;
        let gap = a.f64("min_gap").unwrap_or(3.0).max(0.0);
        let align = a.bool("align_to_road").unwrap_or(true);
        let mut kept: Vec<(Category, DVec2)> = Vec::new();
        let mut items = Vec::new();
        let mut near_another = 0;
        for (cat, _, at, facing, _) in &found {
            let Some(file) = objects.get(cat) else { continue };
            if kept.iter().any(|k| k.0 == *cat && (k.1 - *at).length() < gap) {
                near_another += 1;
                continue;
            }
            kept.push((*cat, *at));
            let mut it = json!({ "file": file, "at": p2(*at), "align_to_road": align });
            if let Some(h) = facing {
                it["heading"] = json!(h.round());
            }
            items.push(it);
        }
        if items.is_empty() {
            return Err(format!("nothing to place: Mapillary found none of {:?} on the map", objects.keys().map(|c| c.name()).collect::<Vec<_>>()));
        }
        let mut by: BTreeMap<&str, usize> = BTreeMap::new();
        for k in &kept {
            *by.entry(k.0.name()).or_default() += 1;
        }
        let placed = self.place_objects(Args(&json!({ "items": items })))?;
        Ok(json!({ "asked": by, "left_out_as_duplicates": near_another, "placed": placed, "attribution": ATTRIBUTION }))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_of_photos() {
        assert_eq!(super::date_of_ms(0), "1970-01-01");
        assert_eq!(super::date_of_ms(1_700_000_000_000), "2023-11-14");
    }
}
