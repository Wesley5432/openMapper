//! Mapillary (https://www.mapillary.com): open street-level photos (CC-BY-SA) and the things
//! its detectors found in them, placed on the map (traffic signs, traffic lights, street
//! lights, crossings, benches...). Read with its API v4; the client token is the player's own,
//! taken from the `MAPILLARY_TOKEN` environment variable (never stored by openMapper).
//!
//! Google Street View is not used: its terms forbid taking data out of its imagery.

use std::time::Duration;

use serde_json::Value;

/// Where the API is.
const GRAPH: &str = "https://graph.mapillary.com";
/// The API refuses a box over 0.01 square degrees: asked in pieces under this.
const PIECE: f64 = 0.09;

/// The token, from the environment.
pub fn token() -> Result<String, String> {
    std::env::var("MAPILLARY_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).ok_or_else(|| {
        "no Mapillary token: make a free client token at https://www.mapillary.com/dashboard/developers and set it in the environment variable MAPILLARY_TOKEN (then start openMapper again)".to_string()
    })
}

fn agent() -> &'static ureq::Agent {
    static A: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    A.get_or_init(|| ureq::Agent::config_builder().user_agent(crate::geo::fetch::USER_AGENT).timeout_global(Some(Duration::from_secs(60))).http_status_as_error(false).build().into())
}

/// A GET with the token in the header (never in the address), the body read up to `limit`.
fn get(url: &str, auth: Option<&str>, limit: u64) -> Result<Vec<u8>, String> {
    let mut req = agent().get(url);
    if let Some(t) = auth {
        req = req.header("Authorization", &format!("OAuth {t}"));
    }
    let mut r = req.call().map_err(|e| format!("Mapillary: {e}"))?;
    let status = r.status().as_u16();
    let body = r.body_mut().with_config().limit(limit).read_to_vec().map_err(|e| format!("Mapillary: {e}"))?;
    match status {
        200 => Ok(body),
        401 | 403 => Err("Mapillary refused the token (MAPILLARY_TOKEN): check it on the developer dashboard".into()),
        429 => Err("Mapillary: too many requests, try again in a minute".into()),
        s => Err(format!("Mapillary: HTTP {s}: {}", String::from_utf8_lossy(&body).chars().take(200).collect::<String>())),
    }
}

fn json_of(url: &str, token: &str) -> Result<Value, String> {
    let body = get(url, Some(token), 32 << 20)?;
    serde_json::from_slice(&body).map_err(|e| format!("Mapillary: {e}"))
}

/// A photo: where it was taken from, the way the camera looked, when.
#[derive(Clone, Debug, PartialEq)]
pub struct Photo {
    pub id: String,
    pub lat: f64,
    pub lon: f64,
    /// Degrees clockwise from north.
    pub heading: f64,
    /// Milliseconds since 1970.
    pub captured_at: i64,
    pub pano: bool,
    pub url: String,
}

/// The photos of an answer (`data`: a list of images with their fields).
pub fn parse_photos(v: &Value) -> Vec<Photo> {
    v.get("data").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|p| {
        let g = p.get("computed_geometry").or_else(|| p.get("geometry"))?;
        let c = g.get("coordinates")?.as_array()?;
        let (lon, lat) = (c.first()?.as_f64()?, c.get(1)?.as_f64()?);
        let heading = p.get("computed_compass_angle").and_then(|x| x.as_f64()).or_else(|| p.get("compass_angle").and_then(|x| x.as_f64())).unwrap_or(0.0);
        let url = p.get("thumb_1024_url").and_then(|x| x.as_str())?.to_string();
        Some(Photo {
            id: p.get("id").map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).unwrap_or_default(),
            lat,
            lon,
            heading: heading.rem_euclid(360.0),
            captured_at: p.get("captured_at").and_then(|x| x.as_i64()).unwrap_or(0),
            pano: p.get("is_pano").and_then(|x| x.as_bool()).unwrap_or(false),
            url,
        })
    }).collect()
}

/// The smallest turn between two headings (degrees).
pub fn turn(a: f64, b: f64) -> f64 {
    ((a - b + 540.0).rem_euclid(360.0) - 180.0).abs()
}

/// Of the photos, the one to show for a place looked at the way `heading` goes: near it and
/// looking that way (a panorama looks every way), newer before older; with no heading, the
/// nearest. `dist` gives a photo's distance (m) from the place.
pub fn best<'a>(photos: &'a [Photo], heading: Option<f64>, dist: impl Fn(&Photo) -> f64) -> Option<&'a Photo> {
    photos.iter().min_by(|a, b| {
        let score = |p: &Photo| {
            let away = match heading {
                Some(h) if !p.pano => turn(p.heading, h) / 6.0,
                _ => 0.0,
            };
            // (a metre is worth 6° of turn; a year older is worth 5 m)
            dist(p) + away + newer(p)
        };
        score(a).total_cmp(&score(b))
    })
}

/// A photo's age as metres of a worse spot: 5 m a year (2014 the oldest Mapillary has).
fn newer(p: &Photo) -> f64 {
    let year_ms = 3.156e10;
    let since_2014 = (p.captured_at as f64 - 1.388e12) / year_ms;
    (13.0 - since_2014).max(0.0) * 5.0
}

/// The photos taken within `radius` metres (at most 50) of a place.
pub fn photos_near(lat: f64, lon: f64, radius: f64) -> Result<Vec<Photo>, String> {
    let t = token()?;
    let url = format!("{GRAPH}/images?fields=id,thumb_1024_url,computed_geometry,geometry,compass_angle,computed_compass_angle,captured_at,is_pano&lat={lat:.7}&lng={lon:.7}&radius={}&limit=50", radius.clamp(5.0, 50.0).round());
    Ok(parse_photos(&json_of(&url, &t)?))
}

/// A photo's picture (the 1024 px one; its address needs no token).
pub fn picture(p: &Photo) -> Result<Vec<u8>, String> {
    get(&p.url, None, 8 << 20)
}

/// What a detection is, for the map: the kinds an OMSI object stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    TrafficLight,
    StreetLight,
    Stop,
    GiveWay,
    NoEntry,
    SpeedLimit,
    NoParking,
    OtherSign,
    Crosswalk,
    Bench,
    Hydrant,
    Bin,
    Pole,
    BusStop,
    Other,
}

impl Category {
    pub const ALL: [Category; 15] = [Category::TrafficLight, Category::StreetLight, Category::Stop, Category::GiveWay, Category::NoEntry, Category::SpeedLimit, Category::NoParking, Category::OtherSign, Category::Crosswalk, Category::Bench, Category::Hydrant, Category::Bin, Category::Pole, Category::BusStop, Category::Other];

    pub fn name(self) -> &'static str {
        match self {
            Category::TrafficLight => "traffic_light",
            Category::StreetLight => "street_light",
            Category::Stop => "stop_sign",
            Category::GiveWay => "give_way_sign",
            Category::NoEntry => "no_entry_sign",
            Category::SpeedLimit => "speed_limit_sign",
            Category::NoParking => "no_parking_sign",
            Category::OtherSign => "other_sign",
            Category::Crosswalk => "crosswalk",
            Category::Bench => "bench",
            Category::Hydrant => "hydrant",
            Category::Bin => "bin",
            Category::Pole => "pole",
            Category::BusStop => "bus_stop",
            Category::Other => "other",
        }
    }

    pub fn of_name(s: &str) -> Option<Category> {
        Category::ALL.into_iter().find(|c| c.name() == s.trim())
    }

    /// Of a Mapillary `object_value` (`regulatory--stop--g1`, `object--street-light`...).
    pub fn of(value: &str) -> Category {
        let v = value.to_ascii_lowercase();
        let has = |s: &str| v.contains(s);
        if has("traffic-light") {
            Category::TrafficLight
        } else if has("street-light") {
            Category::StreetLight
        } else if v.starts_with("regulatory--stop") {
            Category::Stop
        } else if v.starts_with("regulatory--yield") || has("give-way") {
            Category::GiveWay
        } else if v.starts_with("regulatory--no-entry") {
            Category::NoEntry
        } else if v.starts_with("regulatory--maximum-speed-limit") {
            Category::SpeedLimit
        } else if v.starts_with("regulatory--no-parking") || v.starts_with("regulatory--no-stopping") {
            Category::NoParking
        } else if has("crosswalk") {
            Category::Crosswalk
        } else if has("object--bench") {
            Category::Bench
        } else if has("fire-hydrant") {
            Category::Hydrant
        } else if has("trash-can") {
            Category::Bin
        } else if has("bus-stop") || has("--transit") {
            Category::BusStop
        } else if has("object--support--") {
            Category::Pole
        } else if v.starts_with("regulatory--") || v.starts_with("warning--") || v.starts_with("information--") || v.starts_with("complementary--") {
            Category::OtherSign
        } else {
            Category::Other
        }
    }
}

/// A thing a detector found: what, where, which way it faces (none: not known).
#[derive(Clone, Debug, PartialEq)]
pub struct Feature {
    pub value: String,
    pub category: Category,
    pub lat: f64,
    pub lon: f64,
    pub facing: Option<f64>,
    pub last_seen: String,
}

/// The features of an answer.
pub fn parse_features(v: &Value) -> Vec<Feature> {
    v.get("data").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|f| {
        let value = f.get("object_value")?.as_str()?.to_string();
        let c = f.get("geometry")?.get("coordinates")?.as_array()?;
        let (lon, lat) = (c.first()?.as_f64()?, c.get(1)?.as_f64()?);
        Some(Feature {
            category: Category::of(&value),
            value,
            lat,
            lon,
            facing: f.get("aligned_direction").and_then(|x| x.as_f64()).map(|d| d.rem_euclid(360.0)),
            last_seen: f.get("last_seen_at").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        })
    }).collect()
}

/// A box (south, west, north, east) cut into pieces the API takes (each under 0.01 square
/// degrees), as (west, south, east, north) for its `bbox`.
pub fn pieces(b: [f64; 4]) -> Vec<[f64; 4]> {
    let (h, w) = (b[2] - b[0], b[3] - b[1]);
    let (ny, nx) = ((h / PIECE).ceil().max(1.0) as usize, (w / PIECE).ceil().max(1.0) as usize);
    let mut out = Vec::new();
    for iy in 0..ny {
        for ix in 0..nx {
            let s = b[0] + h * iy as f64 / ny as f64;
            let n = b[0] + h * (iy + 1) as f64 / ny as f64;
            let we = b[1] + w * ix as f64 / nx as f64;
            let e = b[1] + w * (ix + 1) as f64 / nx as f64;
            out.push([we, s, e, n]);
        }
    }
    out
}

/// The traffic signs and the other things found in a box (south, west, north, east).
pub fn features(b: [f64; 4]) -> Result<Vec<Feature>, String> {
    let t = token()?;
    let mut out = Vec::new();
    for p in pieces(b) {
        let url = format!("{GRAPH}/map_features?fields=id,object_value,object_type,geometry,aligned_direction,last_seen_at&bbox={:.6},{:.6},{:.6},{:.6}&limit=5000", p[0], p[1], p[2], p[3]);
        out.extend(parse_features(&json_of(&url, &t)?));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detections_have_their_kinds() {
        assert_eq!(Category::of("regulatory--stop--g1"), Category::Stop);
        assert_eq!(Category::of("regulatory--yield--g1"), Category::GiveWay);
        assert_eq!(Category::of("regulatory--maximum-speed-limit-40--g1"), Category::SpeedLimit);
        assert_eq!(Category::of("object--traffic-light--general-upright"), Category::TrafficLight);
        assert_eq!(Category::of("object--street-light"), Category::StreetLight);
        assert_eq!(Category::of("marking--discrete--crosswalk-zebra"), Category::Crosswalk);
        assert_eq!(Category::of("object--support--utility-pole"), Category::Pole);
        assert_eq!(Category::of("warning--curve-left--g1"), Category::OtherSign);
        assert_eq!(Category::of("object--fire-hydrant"), Category::Hydrant);
        for c in Category::ALL {
            assert_eq!(Category::of_name(c.name()), Some(c));
        }
    }

    #[test]
    fn answers_are_read() {
        let v = json!({ "data": [
            { "id": "1", "object_value": "regulatory--stop--g1", "geometry": { "type": "Point", "coordinates": [-34.88, -8.06] }, "aligned_direction": 450.0, "last_seen_at": "2024-03-01T10:00:00+0000" },
            { "id": "2", "geometry": { "coordinates": [0, 0] } }
        ]});
        let f = parse_features(&v);
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].lat, f[0].lon, f[0].facing), (-8.06, -34.88, Some(90.0)));
        let v = json!({ "data": [
            { "id": "10", "thumb_1024_url": "https://x/a.jpg", "computed_geometry": { "coordinates": [-34.88, -8.06] }, "compass_angle": 10.0, "computed_compass_angle": 370.0, "captured_at": 1_700_000_000_000_i64, "is_pano": false },
            { "id": "11", "computed_geometry": { "coordinates": [-34.88, -8.06] } }
        ]});
        let p = parse_photos(&v);
        assert_eq!(p.len(), 1, "a photo with no picture is left out");
        assert_eq!(p[0].heading, 10.0);
    }

    #[test]
    fn the_photo_looking_the_way_asked_is_taken() {
        let at = |id: &str, heading: f64, captured_at: i64| Photo { id: id.into(), lat: 0.0, lon: 0.0, heading, captured_at, pano: false, url: String::new() };
        let photos = [at("north", 0.0, 1_700_000_000_000), at("east", 90.0, 1_700_000_000_000)];
        assert_eq!(best(&photos, Some(80.0), |_| 5.0).unwrap().id, "east");
        assert_eq!(best(&photos, Some(350.0), |_| 5.0).unwrap().id, "north");
        // (the same place and way: the newer)
        let photos = [at("old", 0.0, 1_450_000_000_000), at("new", 0.0, 1_700_000_000_000)];
        assert_eq!(best(&photos, Some(0.0), |_| 5.0).unwrap().id, "new");
        assert_eq!(turn(350.0, 10.0), 20.0);
    }

    #[test]
    fn a_big_box_is_asked_in_pieces_the_api_takes() {
        let p = pieces([-8.2, -35.0, -8.0, -34.8]);
        assert_eq!(p.len(), 9);
        for x in &p {
            assert!((x[2] - x[0]) * (x[3] - x[1]) < 0.01, "{x:?}");
        }
        assert_eq!(pieces([-8.066, -34.885, -8.056, -34.875]).len(), 1);
    }
}
