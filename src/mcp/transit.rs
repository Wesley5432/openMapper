//! Bus lines from real data, for an agent: `osm_lines` (OpenStreetMap's bus routes through the
//! map's stops made lines, trips and tours, as the OpenStreetMap window makes them) and
//! `gtfs_import` (a transit agency's GTFS feed: stops at the kerb, lines, trips with the feed's
//! running times, tours with its departures, as the Import GTFS window does it).
//!
//! Both are the windows' own code (`osm_lines::add`, `gtfs::plan` + `gtfs::apply::apply`);
//! only the choices a person makes there are arguments here.

use std::collections::HashSet;
use std::path::PathBuf;

use glam::DVec2;
use serde_json::{json, Value};

use super::{Args, Server};
use crate::doc::tile_of;
use crate::gtfs::{self, Choice, Day, Feed, Kind};

/// The kind of vehicle by the name an agent gives it.
pub(crate) fn kind_of(s: &str) -> Option<Kind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "bus" | "onibus" | "ônibus" => Some(Kind::Bus),
        "trolleybus" | "trolley" | "trolebus" | "trólebus" => Some(Kind::Trolleybus),
        "tram" | "bonde" | "vlt" => Some(Kind::Tram),
        "other" => Some(Kind::Other),
        _ => None,
    }
}

/// Does a route's number or name match one asked for (case and spaces aside)?
pub(crate) fn wanted(asked: &[String], number: &str, name: &str) -> bool {
    let norm = |s: &str| s.trim().to_lowercase();
    asked.is_empty() || asked.iter().any(|a| norm(a) == norm(number) || (!name.is_empty() && norm(a) == norm(name)))
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Bus => "bus",
        Kind::Trolleybus => "trolleybus",
        Kind::Tram => "tram",
        Kind::Other => "other",
    }
}

impl Server {
    /// `osm_lines`: OpenStreetMap's bus routes through the map (the map's tiles' box) made
    /// lines of the map's stops: a trip for each route with two or more stops on the map (each
    /// at the map's stop within 30 m), its way found along the roads, a tour from 06:00 to
    /// 22:00 for each new line. The stops must be there first (`generate` / `osm_import` with
    /// `stops`, or `bus_stop`).
    pub fn osm_lines(&mut self, a: Args) -> Result<Value, String> {
        let g = self.georef().ok_or("the map is not placed on the Earth: use `osm_import` with `lat` / `lon` first")?;
        let b = crate::ui_osm::bbox(&self.ed, &g).ok_or("the map has no tiles")?;
        let body = crate::geo::fetch::overpass(&crate::osm_lines::query(b))?;
        let routes = crate::osm_lines::parse(&body)?;
        let asked = a.strings("lines");
        let doc = self.ed.doc.as_ref().ok_or("no map is open")?;
        let inside = |p: &DVec2| doc.tiles.contains_key(&tile_of(*p));
        let list: Vec<(String, String, Vec<DVec2>)> = routes
            .iter()
            .filter(|r| wanted(&asked, &r.number, &r.name))
            .map(|r| (r.number.clone(), r.name.clone(), r.stops.iter().map(|p| g.world(p.0, p.1)).collect::<Vec<DVec2>>()))
            .filter(|r| r.2.iter().filter(|p| inside(p)).count() >= 2)
            .collect();
        let mut numbers: Vec<String> = list.iter().map(|r| r.0.clone()).collect();
        numbers.sort();
        numbers.dedup();
        if list.is_empty() {
            let mut found: Vec<String> = routes.iter().map(|r| r.number.clone()).collect();
            found.sort();
            found.dedup();
            return Err(format!("no bus route of OpenStreetMap has two stops or more on the map{}; routes in the box: {}", if asked.is_empty() { String::new() } else { format!(" among {asked:?}") }, if found.is_empty() { "none".into() } else { found.join(", ") }));
        }
        let roots = vec![self.roots.content.clone(), self.roots.omsi.clone()];
        let doc = self.ed.doc.as_mut().ok_or("no map is open")?;
        let stops_on_map = doc.tiles.values().map(|t| t.tile.objects.iter().filter(|o| o.flag == 7).count()).sum::<usize>();
        if stops_on_map == 0 {
            return Err("the map has no bus stops yet: build them first (`osm_import` with `stops: true`, `gtfs_import`, or `bus_stop`)".into());
        }
        let before = crate::history::Snapshot { timetable: Some(doc.timetable.clone()), traffic: Some(doc.traffic.clone()), ..Default::default() };
        let added = crate::osm_lines::add(doc, roots, &list);
        if added.trips > 0 {
            self.ed.history.push_snapshot("Lines from OpenStreetMap", before);
        }
        Ok(json!({
            "routes": list.len(),
            "line_numbers": numbers,
            "lines_added": added.lines,
            "trips": added.trips,
            "trips_routed": added.routed,
            "note": if added.routed < added.trips { "some trips found no way along the roads: see `timetable`, and `check`" } else { "" },
            "attribution": "© OpenStreetMap contributors (ODbL)",
        }))
    }

    /// `gtfs_import`: a GTFS feed (a .zip or a folder) for the map placed on the Earth. With
    /// `preview` only what it would make is told.
    pub fn gtfs_import(&mut self, a: Args) -> Result<Value, String> {
        let path = PathBuf::from(a.str("file").ok_or("`file` is needed: a GTFS .zip or its folder")?);
        let g = self.georef().ok_or("the map is not placed on the Earth: use `osm_import` with `lat` / `lon` first")?;
        let b = crate::ui_osm::bbox(&self.ed, &g).ok_or("the map has no tiles")?;
        // (only what lies within a kilometre or so of the map is kept, as the window does)
        let pad = 0.01;
        let b = [b[0] - pad, b[1] - pad, b[2] + pad, b[3] + pad];
        let files = gtfs::files_of(&path)?;
        let feed = Feed::read(&files, |la, lo| la >= b[0] && la <= b[2] && lo >= b[1] && lo <= b[3])?;
        // the vehicles (bus and trolleybus unless told)
        let kinds: Vec<Kind> = {
            let k: Vec<Kind> = a.strings("kinds").iter().filter_map(|s| kind_of(s)).collect();
            if k.is_empty() { vec![Kind::Bus, Kind::Trolleybus] } else { k }
        };
        let mut through = vec![0usize; feed.routes.len()];
        for t in feed.trips.iter().filter(|t| !t.calls.is_empty()) {
            through[t.route] += 1;
        }
        let asked = a.strings("routes");
        let routes: HashSet<usize> = (0..feed.routes.len())
            .filter(|r| through[*r] > 0 && kinds.contains(&feed.routes[*r].kind))
            .filter(|r| wanted(&asked, feed.routes[*r].number(), &feed.routes[*r].long_name))
            .collect();
        let all_near: Vec<Value> = {
            let mut v: Vec<usize> = (0..feed.routes.len()).filter(|r| through[*r] > 0).collect();
            v.sort_by(|x, y| feed.routes[*x].number().cmp(feed.routes[*y].number()));
            v.iter().map(|r| json!({ "number": feed.routes[*r].number(), "name": feed.routes[*r].long_name, "kind": kind_name(feed.routes[*r].kind), "trips": through[*r] })).collect()
        };
        // the days: the busiest weekday (every day), the week (weekday, Saturday, Sunday), or a date
        let busiest = [feed.busiest(|d| d < 5), feed.busiest(|d| d == 5), feed.busiest(|d| d == 6)];
        let days: Vec<Day> = match a.str("days").unwrap_or("busiest") {
            "busiest" => busiest[0].map(|d| vec![Day { date: d, mask: crate::timetable::ALL_DAYS }]).unwrap_or_default(),
            "week" => [(busiest[0], gtfs::MON_FRI), (busiest[1], gtfs::SATURDAY), (busiest[2], gtfs::SUNDAY)].into_iter().filter_map(|(d, mask)| d.map(|date| Day { date, mask })).collect(),
            date => gtfs::parse_date(date).map(|d| vec![Day { date: d, mask: crate::timetable::ALL_DAYS }]).ok_or_else(|| format!("`days` is busiest, week or a date (YYYY-MM-DD or YYYYMMDD), not {date:?}"))?,
        };
        if days.is_empty() {
            return Err("the feed runs no trips near the map on any day".into());
        }
        let choice = Choice { routes: routes.clone(), days: days.clone(), exact: a.bool("exact").unwrap_or(true) };
        let margin = a.f64("margin").unwrap_or(20.0).max(0.0);
        let doc = self.ed.doc.as_ref().ok_or("no map is open")?;
        let plan = gtfs::plan(&feed, &choice, |s| {
            let p = g.world(s.lat, s.lon);
            [DVec2::ZERO, DVec2::new(margin, 0.0), DVec2::new(-margin, 0.0), DVec2::new(0.0, margin), DVec2::new(0.0, -margin)].iter().all(|d| doc.tiles.contains_key(&tile_of(p + *d))).then_some(p)
        });
        let about = json!({
            "agencies": feed.agencies,
            "span": feed.span().map(|(x, y)| [gtfs::date_text(x), gtfs::date_text(y)]),
            "days": days.iter().map(|d| gtfs::date_text(d.date)).collect::<Vec<_>>(),
            "routes_near_the_map": all_near,
            "routes_chosen": routes.len(),
            "plan": { "stops": plan.stops.len(), "stops_off_the_map": plan.outside, "lines": plan.lines.iter().map(|l| l.name.clone()).collect::<Vec<_>>(), "trips": plan.patterns.len(), "departures": plan.departures.len() },
        });
        if a.bool("preview").unwrap_or(false) {
            return Ok(json!({ "preview": true, "feed": about }));
        }
        if !self.allow_edit {
            return Err("the server is read-only: start it with --allow-edit (or give `preview: true`)".into());
        }
        if plan.stops.is_empty() {
            return Err(format!("none of the chosen routes' stops lie on the map on that day: {about}"));
        }
        let stop_object = match a.str("stop") {
            Some(s) => s.to_string(),
            None => self.lib.find("Sceneryobjects\\Generic\\bus_stop.sco").map(|x| x.rel.clone()).or_else(|| self.lib.assets.iter().find(|x| x.is_bus_stop).map(|x| x.rel.clone())).ok_or("no bus stop in the catalogue: give `stop`")?,
        };
        let opts = gtfs::apply::Options { stop_object, at_road: a.bool("at_road").unwrap_or(true), lines: a.bool("lines").unwrap_or(true), masks: days.iter().map(|d| d.mask).collect(), turn: a.f64("turn").unwrap_or(2.0) as f32 };
        let roots = vec![self.roots.content.clone(), self.roots.omsi.clone()];
        let omsi = self.roots.omsi.clone();
        let r = gtfs::apply::apply(&mut self.ed, &mut self.assets, roots, &omsi, &plan, &opts);
        Ok(json!({
            "feed": about,
            "made": { "stops_placed": r.placed, "stops_reused": r.reused, "no_road_near": r.no_road, "off_the_map": r.outside, "lines": r.lines, "trips": r.trips, "trips_routed": r.routed, "tours": r.tours, "departures": r.departures },
            "report": r.text(),
        }))
    }
}
