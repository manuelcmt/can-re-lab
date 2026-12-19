//! Vehicle profiles: a DBC plus details (make, model, year, notes) and the provenance of every
//! signal found with the lab (recording, how it was verified). One folder per profile:
//! `<profiles>/<slug>/profile.json` and `<slug>/vehicle.dbc`; `<profiles>/active` names the active
//! one. The active profile's DBC is the engine's schema: it decodes the live bus, and every
//! change to the schema (register_dbc_signal, import_dbc, a wizard result) is saved back to it.

use std::path::{Path, PathBuf};

use can_captur_core::dbc::DbcDatabase;
use serde_json::{json, Value};

use crate::state::AppState;

pub struct ProfileStore {
    pub dir: PathBuf,
    pub active: Option<String>,
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A folder-safe slug from a name ("VW Golf 7 2016" -> "vw-golf-7-2016").
pub fn slugify(name: &str) -> String {
    let mut s = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() { "profile".into() } else { s.chars().take(60).collect() }
}

impl ProfileStore {
    pub fn open(dir: PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let active = std::fs::read_to_string(dir.join("active"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| dir.join(s).join("profile.json").is_file());
        Ok(Self { dir, active })
    }

    fn folder(&self, slug: &str) -> Result<PathBuf, String> {
        if slug.is_empty() || slugify(slug) != slug {
            return Err(format!("bad profile id '{slug}'"));
        }
        Ok(self.dir.join(slug))
    }

    pub fn meta(&self, slug: &str) -> Result<Value, String> {
        let p = self.folder(slug)?.join("profile.json");
        let text = std::fs::read_to_string(&p).map_err(|_| format!("no profile '{slug}'"))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))
    }

    fn write_meta(&self, slug: &str, meta: &Value) -> Result<(), String> {
        write_atomic(&self.folder(slug)?.join("profile.json"), serde_json::to_string_pretty(meta).unwrap_or_default().as_bytes())
    }

    pub fn dbc_text(&self, slug: &str) -> Result<String, String> {
        Ok(std::fs::read_to_string(self.folder(slug)?.join("vehicle.dbc")).unwrap_or_default())
    }

    pub fn list(&self) -> Vec<Value> {
        let mut out = vec![];
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return out };
        for e in rd.flatten() {
            let Some(slug) = e.file_name().to_str().map(str::to_string) else { continue };
            if let Ok(mut m) = self.meta(&slug) {
                let signals = DbcDatabase::parse(&self.dbc_text(&slug).unwrap_or_default()).map_or(0, |d| d.signal_count());
                m["id"] = json!(slug);
                m["signal_count"] = json!(signals);
                m["active"] = json!(self.active.as_deref() == Some(slug.as_str()));
                out.push(m);
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m["updated"].as_u64().unwrap_or(0)));
        out
    }

    /// Creates a profile from details (`name` required; make, model, year, notes), with a DBC
    /// text (an imported .dbc) or a copy of another profile's DBC (`from`), else empty.
    pub fn create(&mut self, details: &Value, dbc_text: Option<&str>, from: Option<&str>) -> Result<String, String> {
        let name = details["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or("a profile needs a name")?;
        let base = slugify(name);
        let mut slug = base.clone();
        let mut n = 2;
        while self.dir.join(&slug).exists() {
            slug = format!("{base}-{n}");
            n += 1;
        }
        let dbc = match (dbc_text, from) {
            (Some(t), _) => {
                DbcDatabase::parse(t)?; // refuse what does not parse
                t.to_string()
            }
            (None, Some(f)) => self.dbc_text(f)?,
            (None, None) => String::new(),
        };
        let mut signals = json!({});
        if let Some(f) = from {
            signals = self.meta(f)?["signals"].clone();
        }
        let t = now_s();
        let meta = json!({
            "name": name,
            "make": details["make"].as_str().unwrap_or(""),
            "model": details["model"].as_str().unwrap_or(""),
            "year": details["year"].as_str().map(str::to_string).or_else(|| details["year"].as_u64().map(|y| y.to_string())).unwrap_or_default(),
            "notes": details["notes"].as_str().unwrap_or(""),
            "created": t, "updated": t,
            "source": if dbc_text.is_some() { "imported .dbc" } else if from.is_some() { "copy" } else { "new" },
            "signals": signals,
        });
        std::fs::create_dir_all(self.dir.join(&slug)).map_err(|e| e.to_string())?;
        self.write_meta(&slug, &meta)?;
        write_atomic(&self.folder(&slug)?.join("vehicle.dbc"), dbc.as_bytes())?;
        Ok(slug)
    }

    pub fn update_details(&self, slug: &str, details: &Value) -> Result<Value, String> {
        let mut m = self.meta(slug)?;
        for k in ["name", "make", "model", "year", "notes"] {
            if let Some(v) = details.get(k).filter(|v| !v.is_null()) {
                m[k] = json!(v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()));
            }
        }
        m["updated"] = json!(now_s());
        self.write_meta(slug, &m)?;
        Ok(m)
    }

    pub fn set_active(&mut self, slug: Option<&str>) -> Result<(), String> {
        match slug {
            Some(s) => {
                self.meta(s)?;
                write_atomic(&self.dir.join("active"), s.as_bytes())?;
            }
            None => {
                let _ = std::fs::remove_file(self.dir.join("active"));
            }
        }
        self.active = slug.map(str::to_string);
        Ok(())
    }

    /// Saves the schema into the active profile (no-op without one).
    pub fn save_dbc(&self, db: &DbcDatabase) -> Result<(), String> {
        let Some(slug) = &self.active else { return Ok(()) };
        write_atomic(&self.folder(slug)?.join("vehicle.dbc"), db.to_dbc_string().as_bytes())?;
        let mut m = self.meta(slug)?;
        m["updated"] = json!(now_s());
        self.write_meta(slug, &m)
    }

    /// Records where a signal of the active profile came from / how it was verified
    /// (`"0x2E4/SteeringAngle" -> {verified, recording, ...}`), merged into what is there.
    pub fn note_signal(&self, key: &str, info: Value) -> Result<(), String> {
        let Some(slug) = &self.active else { return Ok(()) };
        let mut m = self.meta(slug)?;
        if !m["signals"].is_object() {
            m["signals"] = json!({});
        }
        let entry = &mut m["signals"][key];
        if !entry.is_object() {
            *entry = json!({});
        }
        if let (Some(e), Some(i)) = (entry.as_object_mut(), info.as_object()) {
            for (k, v) in i {
                e.insert(k.clone(), v.clone());
            }
            e.insert("at".into(), json!(now_s()));
        }
        m["updated"] = json!(now_s());
        self.write_meta(slug, &m)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

// --- state glue ---

impl AppState {
    /// Activates a profile: its DBC replaces the engine's schema (None: no profile, empty schema
    /// kept as is).
    pub fn activate_profile(&self, slug: Option<&str>) -> Result<Value, String> {
        let mut store = self.profiles.lock().unwrap_or_else(|p| p.into_inner());
        let store = store.as_mut().ok_or("profiles are not enabled (--no-persist)")?;
        let text = match slug {
            Some(s) => store.dbc_text(s)?,
            None => String::new(),
        };
        let db = if text.trim().is_empty() { DbcDatabase::default() } else { DbcDatabase::parse(&text)? };
        store.set_active(slug)?;
        let n = db.signal_count();
        self.engine().dbc = db;
        self.emit(json!({"type": "profile", "state": "activated", "id": slug, "signals": n}));
        Ok(json!({"active": slug, "dbc_signals": n}))
    }

    /// After any schema change: save it into the active profile and tell the pages.
    pub fn schema_changed(&self) {
        let db = self.engine().dbc.clone();
        if let Some(store) = self.profiles.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            if let Err(e) = store.save_dbc(&db) {
                eprintln!("[can-mcp] could not save the active profile: {e}");
            }
        }
    }

    pub fn note_signal(&self, key: &str, info: Value) {
        if let Some(store) = self.profiles.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            if let Err(e) = store.note_signal(key, info) {
                eprintln!("[can-mcp] could not update the profile: {e}");
            }
        }
    }

    pub fn active_profile(&self) -> Option<Value> {
        let store = self.profiles.lock().unwrap_or_else(|p| p.into_inner());
        let store = store.as_ref()?;
        let slug = store.active.clone()?;
        let mut m = store.meta(&slug).ok()?;
        m["id"] = json!(slug);
        Some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_copy_activate_and_save() {
        let dir = std::env::temp_dir().join(format!("profiles-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = ProfileStore::open(dir.clone()).unwrap();
        let dbc = "VERSION \"\"\n\nBO_ 740 MSG_2E4: 8 Vector__XXX\n SG_ SteeringAngle : 0|16@1- (0.1,0) [-3276.8|3276.7] \"deg\" Vector__XXX\n";
        let a = s.create(&json!({"name": "Bench rig", "make": "lab", "year": 2026}), Some(dbc), None).unwrap();
        assert_eq!(a, "bench-rig");
        let b = s.create(&json!({"name": "Bench rig"}), None, Some(&a)).unwrap();
        assert_eq!(b, "bench-rig-2");
        assert!(s.dbc_text(&b).unwrap().contains("SteeringAngle"));
        s.set_active(Some(&b)).unwrap();
        assert_eq!(ProfileStore::open(dir.clone()).unwrap().active.as_deref(), Some("bench-rig-2"));
        s.note_signal("0x2E4/SteeringAngle", json!({"verified": "PASS (landmarks)", "recording": "steer-follow-2"})).unwrap();
        let l = s.list();
        assert_eq!(l.len(), 2);
        let m = l.iter().find(|m| m["id"] == "bench-rig-2").unwrap();
        assert_eq!(m["active"], true);
        assert_eq!(m["signal_count"], 1);
        assert_eq!(m["signals"]["0x2E4/SteeringAngle"]["recording"], "steer-follow-2");
        assert_eq!(m["year"], "");
        assert_eq!(s.meta(&a).unwrap()["year"], "2026");
        assert!(s.meta("../etc").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
