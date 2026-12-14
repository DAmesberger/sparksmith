//! The user's fab profile library: one versioned JSON
//! [`ProfileFile`] per profile in `UserDirs::config/fab-profiles/`, named
//! `<id>.json`. Writes are atomic; reads are bounded; an unsupported format
//! or a damaged file is reported, never rewritten or silently skipped.
//!
//! A project never reads this folder to evaluate its rules: it embeds a
//! snapshot of its profile (`ProjectRules::profile`). The library supplies
//! profiles to choose for a new board or to switch to: the ones a user
//! imported, saved or wrote from a fabricator's published capabilities,
//! and the read-only shipped ones ([`shipped_profiles`]): the sourced
//! files in the shipped library's `profiles/` shelf, read at run time. A
//! user profile with a shipped profile's id takes its place. Which profile
//! a new board starts on is shipped data too
//! (`defaults/new-project.json`, [`crate::new_project`]), unless the
//! user's Settings name another.
use crate::library_folder::{pretty, read_bounded};
use crate::persistence::{WriteProtected, atomic_create, atomic_write, atomic_write_over};
use crate::settings::UserDirs;
use crate::shipped::{Shelf, ShippedLibrary};
use crate::{Error, Result};
use sparksmith_core::rules::{PROFILE_FILE_FORMAT, ProfileFile, RuleProfile};
use std::path::{Path, PathBuf};

/// The library folder's name under the user config directory.
pub const PROFILES_DIR: &str = "fab-profiles";
/// The extension of a profile file.
pub const EXTENSION: &str = "json";
/// Bytes of one profile file.
pub const MAX_PROFILE_FILE_BYTES: usize = 256 * 1024;
/// Profiles the library holds.
pub const MAX_LIBRARY_PROFILES: usize = 256;
/// Bytes of a library profile's id (it names its file).
pub const MAX_ID: usize = 64;

/// A file in the library folder that could not be read as a profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub file: PathBuf,
    pub message: String,
}

/// What [`ProfileLibrary::list`] found: the readable profiles, sorted by
/// name, every file it could not use, and the shipped profiles no user
/// profile replaces.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listing {
    pub profiles: Vec<RuleProfile>,
    pub problems: Vec<Problem>,
    pub builtins: Vec<RuleProfile>,
}

/// The shipped profile files: every `.json` file in the shipped library's
/// `profiles/` shelf, in file-name order, each named `<id>.json`. A file
/// that does not read as a profile is an error naming it.
fn shipped_files(shipped: &ShippedLibrary) -> Result<Vec<ProfileFile>> {
    let names = shipped.list(Shelf::Profiles, &format!(".{EXTENSION}"))?;
    if names.len() > MAX_LIBRARY_PROFILES {
        return Err(Error::TooLarge(format!(
            "{} holds more than {MAX_LIBRARY_PROFILES} profiles",
            shipped.shelf(Shelf::Profiles).display()
        )));
    }
    let limit = u64::try_from(MAX_PROFILE_FILE_BYTES).unwrap_or(u64::MAX);
    names
        .iter()
        .map(|name| {
            let path = shipped.shelf(Shelf::Profiles).join(name);
            let named = |e: Error| Error::Invalid(format!("{}: {e}", path.display()));
            let file = decode_file(&shipped.read(Shelf::Profiles, name, limit).map_err(named)?)
                .map_err(named)?;
            if name.strip_suffix(&format!(".{EXTENSION}")) != Some(file.profile.id.as_str()) {
                return Err(named(Error::Invalid(format!(
                    "the file name does not match its profile id {}",
                    file.profile.id
                ))));
            }
            Ok(file)
        })
        .collect()
}

/// The shipped profiles ([`shipped_files`]).
pub fn shipped_profiles(shipped: &ShippedLibrary) -> Result<Vec<RuleProfile>> {
    Ok(shipped_files(shipped)?
        .into_iter()
        .map(|file| file.profile)
        .collect())
}

/// [`shipped_profiles`] of the located shipped library.
pub fn shipped_from_env() -> Result<Vec<RuleProfile>> {
    shipped_profiles(&ShippedLibrary::locate()?)
}

/// The shipped profile a new board starts on when the user's Settings name
/// none (`defaults/new-project.json`).
fn shipped_default(shipped: &ShippedLibrary) -> Result<RuleProfile> {
    let id = crate::new_project::load(shipped)?.fab_profile;
    shipped_profiles(shipped)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| not_found(&id))
}

/// The user profile library folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileLibrary {
    dir: PathBuf,
    shipped: ShippedLibrary,
}

/// `text` as a library id: lower-case ASCII letters, digits and single
/// dashes, at most [`MAX_ID`] bytes; "profile" when nothing is left.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= MAX_ID {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() {
        "profile".into()
    } else {
        out
    }
}

/// Whether `id` is a library id ([`slug`]'s alphabet, at most [`MAX_ID`]).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

/// A profile the library may store: [`RuleProfile::validate`] (which
/// needs a publisher and a date) and a library id.
pub fn check(profile: &RuleProfile) -> Result<()> {
    profile.validate()?;
    if !valid_id(&profile.id) {
        return Err(Error::Invalid(format!(
            "the profile id {:?} must be lower-case letters, digits and dashes, at most {MAX_ID} bytes",
            profile.id
        )));
    }
    Ok(())
}

/// The versioned JSON of one profile file.
pub fn encode(profile: &RuleProfile) -> Result<Vec<u8>> {
    profile.validate()?;
    let bytes = pretty(&ProfileFile {
        format: PROFILE_FILE_FORMAT,
        profile: profile.clone(),
    })?;
    if bytes.len() > MAX_PROFILE_FILE_BYTES {
        return Err(Error::TooLarge(format!(
            "a profile file exceeds {} KiB",
            MAX_PROFILE_FILE_BYTES >> 10
        )));
    }
    Ok(bytes)
}

/// Decode one profile file: its format must be [`PROFILE_FILE_FORMAT`]
/// and its profile valid.
pub fn decode(bytes: &[u8]) -> Result<RuleProfile> {
    decode_file(bytes).map(|file| file.profile)
}

/// [`decode`], keeping the whole file.
fn decode_file(bytes: &[u8]) -> Result<ProfileFile> {
    if bytes.len() > MAX_PROFILE_FILE_BYTES {
        return Err(Error::TooLarge(format!(
            "a profile file exceeds {} KiB",
            MAX_PROFILE_FILE_BYTES >> 10
        )));
    }
    // Read the format first, so a newer file is refused as unsupported
    // rather than as malformed.
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    match value.get("format").and_then(serde_json::Value::as_u64) {
        Some(format) if format == u64::from(PROFILE_FILE_FORMAT) => {}
        Some(format) => {
            return Err(Error::Document(sparksmith_core::Error::Unsupported(
                format!("unsupported fab profile format {format}"),
            )));
        }
        None => {
            return Err(Error::Invalid(
                "not a fab profile file: it has no format".into(),
            ));
        }
    }
    let file: ProfileFile = serde_json::from_value(value)?;
    file.profile.validate()?;
    Ok(file)
}

/// Read and decode a profile file anywhere (an import).
pub fn read_profile_file(path: &Path) -> Result<RuleProfile> {
    decode(&read_bounded(path, MAX_PROFILE_FILE_BYTES)?)
}

/// Write `profile` to a new file at `path` (an export). An existing file
/// is never replaced.
pub fn export(profile: &RuleProfile, path: &Path) -> Result<()> {
    if path.extension().is_none_or(|e| e != EXTENSION) {
        return Err(Error::Invalid(
            "use a .json filename for a fab profile".into(),
        ));
    }
    if path.as_os_str().len() > crate::settings::MAX_PATH {
        return Err(Error::Invalid("the profile path is too long".into()));
    }
    atomic_create(path, &encode(profile)?)
}

/// [`export`], replacing an existing file at `path` (the desktop's save
/// dialog has already asked), but not a write-protected one.
pub fn export_replacing(profile: &RuleProfile, path: &Path) -> Result<()> {
    if path.extension().is_none_or(|e| e != EXTENSION) {
        return Err(Error::Invalid(
            "use a .json filename for a fab profile".into(),
        ));
    }
    atomic_write_over(path, &encode(profile)?, WriteProtected::Refuse)
}

fn not_found(id: &str) -> Error {
    Error::Document(sparksmith_core::Error::NotFound(format!(
        "no fab profile {id}"
    )))
}

impl ProfileLibrary {
    /// The user profiles in `dir` over the profiles `shipped` holds.
    pub fn new(dir: PathBuf, shipped: ShippedLibrary) -> Self {
        Self { dir, shipped }
    }

    /// `fab-profiles/` in the user config directory, over the located
    /// shipped library.
    pub fn from_dirs(dirs: &UserDirs) -> Result<Self> {
        Ok(Self::new(
            dirs.config.join(PROFILES_DIR),
            ShippedLibrary::locate()?,
        ))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The shipped library the read-only profiles come from.
    pub fn shipped(&self) -> &ShippedLibrary {
        &self.shipped
    }

    /// The read-only shipped profiles ([`shipped_profiles`]).
    pub fn builtins(&self) -> Result<Vec<RuleProfile>> {
        shipped_profiles(&self.shipped)
    }

    /// The id of the profile a new board starts on when the user's
    /// Settings name none: shipped data (`defaults/new-project.json`).
    pub fn default_id(&self) -> Result<String> {
        Ok(crate::new_project::load(&self.shipped)?.fab_profile)
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            return Err(not_found(id));
        }
        Ok(self.dir.join(format!("{id}.{EXTENSION}")))
    }

    /// The profile files, sorted by file name; at most
    /// [`MAX_LIBRARY_PROFILES`] are read and the rest are reported.
    fn files(&self) -> Result<(Vec<PathBuf>, Vec<Problem>)> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), Vec::new()));
            }
            Err(error) => return Err(error.into()),
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == EXTENSION) && path.is_file() {
                files.push(path);
            }
            // A runaway folder is still bounded: stop collecting well past
            // the limit; the excess is reported below.
            if files.len() > MAX_LIBRARY_PROFILES * 4 {
                break;
            }
        }
        files.sort();
        let mut problems = Vec::new();
        if files.len() > MAX_LIBRARY_PROFILES {
            for file in files.split_off(MAX_LIBRARY_PROFILES) {
                problems.push(Problem {
                    file,
                    message: format!(
                        "not read: the library holds at most {MAX_LIBRARY_PROFILES} profiles"
                    ),
                });
            }
        }
        Ok((files, problems))
    }

    /// Every profile in the folder, sorted by name; a missing folder is an
    /// empty library. A damaged, unsupported or misnamed file is a
    /// [`Problem`], never dropped silently.
    pub fn list(&self) -> Result<Listing> {
        let (files, mut problems) = self.files()?;
        let mut profiles = Vec::new();
        for file in files {
            match read_profile_file(&file) {
                Ok(profile)
                    if file.file_stem().and_then(|s| s.to_str()) == Some(profile.id.as_str()) =>
                {
                    profiles.push(profile);
                }
                Ok(profile) => problems.push(Problem {
                    message: format!("the file name does not match its profile id {}", profile.id),
                    file,
                }),
                Err(error) => problems.push(Problem {
                    file,
                    message: error.to_string(),
                }),
            }
        }
        profiles.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        let builtins = self
            .builtins()?
            .into_iter()
            .filter(|b| !profiles.iter().any(|p| p.id == b.id))
            .collect();
        Ok(Listing {
            profiles,
            problems,
            builtins,
        })
    }

    /// One profile by id: the user's, else the shipped one.
    pub fn get(&self, id: &str) -> Result<RuleProfile> {
        match self.user(id) {
            Err(error) if error.code() == "not_found" => self
                .builtins()?
                .into_iter()
                .find(|p| p.id == id)
                .ok_or(error),
            other => other,
        }
    }

    /// One user profile by id.
    fn user(&self, id: &str) -> Result<RuleProfile> {
        let path = self.path(id)?;
        if !path.is_file() {
            return Err(not_found(id));
        }
        let profile = read_profile_file(&path)?;
        if profile.id != id {
            return Err(Error::Invalid(format!(
                "{} holds the profile {}, not {id}",
                path.display(),
                profile.id
            )));
        }
        Ok(profile)
    }

    /// Refuse a name another library profile already shows (ignoring
    /// case), except the profile `id` itself.
    fn check_name(&self, listing: &Listing, name: &str, id: &str) -> Result<()> {
        let taken = |p: &RuleProfile| p.id != id && p.name.trim().eq_ignore_ascii_case(name.trim());
        if listing.profiles.iter().any(taken) {
            return Err(Error::Document(sparksmith_core::Error::Conflict(format!(
                "a fab profile named {} exists; choose another name",
                name.trim()
            ))));
        }
        Ok(())
    }

    /// Add a new profile; its id must be free. Returns what was stored.
    pub fn create(&self, profile: &RuleProfile) -> Result<RuleProfile> {
        check(profile)?;
        let listing = self.list()?;
        if listing.profiles.len() + listing.problems.len() >= MAX_LIBRARY_PROFILES {
            return Err(Error::TooLarge(format!(
                "the profile library holds at most {MAX_LIBRARY_PROFILES} profiles"
            )));
        }
        self.check_name(&listing, &profile.name, &profile.id)?;
        let path = self.path(&profile.id)?;
        std::fs::create_dir_all(&self.dir)?;
        match atomic_create(&path, &encode(profile)?) {
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(Error::Document(sparksmith_core::Error::Conflict(format!(
                    "a user fab profile {} exists",
                    profile.id
                ))))
            }
            other => other.map(|()| profile.clone()),
        }
    }

    /// Replace an existing profile's content (same id).
    pub fn replace(&self, profile: &RuleProfile) -> Result<RuleProfile> {
        check(profile)?;
        self.user(&profile.id)?;
        let listing = self.list()?;
        self.check_name(&listing, &profile.name, &profile.id)?;
        atomic_write(&self.path(&profile.id)?, &encode(profile)?)?;
        Ok(profile.clone())
    }

    /// Give a profile a new shown name; its id (and file) stays, so
    /// projects that snapshotted it keep naming the same lineage.
    pub fn rename(&self, id: &str, name: &str) -> Result<RuleProfile> {
        let mut profile = self.user(id)?;
        profile.name = name.trim().to_owned();
        self.replace(&profile)
    }

    /// Remove a profile file. Projects keep their snapshots.
    pub fn delete(&self, id: &str) -> Result<()> {
        let path = self.path(id)?;
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(not_found(id)),
            other => Ok(other?),
        }
    }

    /// An id for `name` the library does not use.
    pub fn free_id(&self, name: &str) -> Result<String> {
        let listing = self.list()?;
        let base = slug(name);
        let taken = |id: &str| {
            listing.profiles.iter().any(|p| p.id == id) || self.path(id).is_ok_and(|p| p.exists())
        };
        if !taken(&base) {
            return Ok(base);
        }
        for n in 2..=MAX_LIBRARY_PROFILES + 1 {
            let suffix = format!("-{n}");
            let mut stem = base.clone();
            stem.truncate(MAX_ID - suffix.len());
            let id = format!("{}{suffix}", stem.trim_end_matches('-'));
            if !taken(&id) {
                return Ok(id);
            }
        }
        Err(Error::TooLarge(
            "no free profile id; delete unused profiles".into(),
        ))
    }

    /// A free name derived from `name` ("Fab 6 mil (2)").
    fn free_name(&self, name: &str) -> Result<String> {
        let listing = self.list()?;
        let taken = |n: &str| {
            listing
                .profiles
                .iter()
                .any(|p| p.name.trim().eq_ignore_ascii_case(n.trim()))
        };
        if !taken(name) {
            return Ok(name.trim().to_owned());
        }
        for n in 2..=MAX_LIBRARY_PROFILES + 1 {
            let candidate = format!("{} ({n})", name.trim());
            if !taken(&candidate) {
                return Ok(candidate);
            }
        }
        Err(Error::TooLarge(
            "no free profile name; delete unused profiles".into(),
        ))
    }

    /// Save `profile` (from a project or the panel) as a new library
    /// profile named `name` with a fresh id; its sources are kept.
    pub fn save_as(&self, profile: &RuleProfile, name: &str) -> Result<RuleProfile> {
        let mut stored = profile.clone();
        stored.name = name.trim().to_owned();
        stored.id = self.free_id(name)?;
        self.create(&stored)
    }

    /// Import a profile file: decoded and checked, stored under its own id
    /// when free (else a fresh one) and a free name. The source file is not
    /// changed.
    pub fn import(&self, path: &Path) -> Result<RuleProfile> {
        let mut profile = read_profile_file(path)?;
        let id_free = valid_id(&profile.id) && !self.path(&profile.id).is_ok_and(|p| p.exists());
        if !id_free {
            profile.id = self.free_id(&profile.name)?;
        }
        profile.name = self.free_name(&profile.name)?;
        self.create(&profile)
    }
}

/// The profile a new board starts with: `choice` (a library id), else the
/// user's default (`UserSettings::default_rule_profile`), else the shipped
/// default ([`ProfileLibrary::default_id`]): a board is never created
/// without rules. One that does not read is an error naming it, never
/// another in its place ([`for_new_board_shown`] for a window, which says
/// so).
pub fn for_new_board(
    library: &ProfileLibrary,
    choice: Option<&str>,
    default: Option<&str>,
) -> Result<RuleProfile> {
    match choice.or(default) {
        Some(id) => library.get(id),
        None => library.get(&library.default_id()?),
    }
}

/// [`for_new_board`] for a window, which always has a board to show: when
/// the user's `default` does not read, the shipped default and what to say
/// of it, naming the one that is missing.
pub fn for_new_board_shown(
    library: &ProfileLibrary,
    default: Result<Option<String>>,
) -> Result<(RuleProfile, Option<String>)> {
    let missing = match default {
        Err(error) => format!("Your settings could not be read ({error})"),
        Ok(default) => match for_new_board(library, None, default.as_deref()) {
            Ok(profile) => return Ok((profile, None)),
            Err(error) => {
                let id = match default {
                    Some(id) => id,
                    None => library.default_id()?,
                };
                if error.code() == "not_found" {
                    format!("Your default fab profile ‘{id}’ is no longer among your fab profiles")
                } else {
                    format!("Your default fab profile ‘{id}’ could not be read ({error})")
                }
            }
        },
    };
    let profile = shipped_default(&library.shipped)?;
    let said = format!(
        "{missing}, so the new board starts on {}. Choose a default in Settings › Rules",
        profile.name
    );
    Ok((profile, Some(said)))
}

/// The user's default fab profile id (Settings), if one is set.
pub fn default_id_from_env() -> Result<Option<String>> {
    let path = UserDirs::from_env()?.settings_path();
    Ok(if path.is_file() {
        crate::settings::read_settings(&path)?.default_rule_profile
    } else {
        None
    })
}

/// [`for_new_board`] with the user's library and settings.
pub fn for_new_board_from_env(choice: Option<&str>) -> Result<RuleProfile> {
    let default = match choice {
        Some(_) => None,
        None => default_id_from_env()?,
    };
    for_new_board(
        &ProfileLibrary::from_dirs(&UserDirs::from_env()?)?,
        choice,
        default.as_deref(),
    )
}

/// [`for_new_board_shown`] with the user's library and settings; without a
/// user folder there is no default to miss.
pub fn for_new_board_shown_from_env() -> Result<(RuleProfile, Option<String>)> {
    match UserDirs::from_env() {
        Ok(dirs) => for_new_board_shown(&ProfileLibrary::from_dirs(&dirs)?, default_id_from_env()),
        Err(_) => Ok((shipped_default(&ShippedLibrary::locate()?)?, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::rules::BoardSetting;

    fn shipped() -> Result<ShippedLibrary> {
        ShippedLibrary::locate()
    }

    /// The text of a shipped profile file.
    fn shipped_text(name: &str) -> Result<String> {
        String::from_utf8(shipped()?.read(Shelf::Profiles, name, 1 << 20)?)
            .map_err(|e| Error::Invalid(e.to_string()))
    }

    /// The shipped JLCPCB 2-layer profile.
    fn jlcpcb() -> Result<RuleProfile> {
        decode(shipped_text("jlcpcb-2-layer.json")?.as_bytes())
    }

    fn library_in(dir: PathBuf) -> Result<ProfileLibrary> {
        Ok(ProfileLibrary::new(dir, shipped()?))
    }

    fn user(name: &str) -> Result<RuleProfile> {
        let mut p = jlcpcb()?;
        p.id = slug(name);
        p.name = name.into();
        Ok(p)
    }

    #[test]
    fn the_shipped_example_profile_is_sourced_and_complete() -> Result<()> {
        let p = jlcpcb()?;
        assert_eq!(p.source.publisher, "JLCPCB");
        assert_eq!(
            p.source.url,
            "https://jlcpcb.com/capabilities/pcb-capabilities"
        );
        assert_eq!(p.source.date, "2026-11-14");
        assert!(matches!(
            p.drill_files,
            sparksmith_core::rules::DrillFiles::NotPublished { .. }
        ));
        // Formulas resolve: the preferred via pad and the stroke share.
        assert!((p.rules().holes.via_diameter_default_nm.to_mm_f64() - 0.45).abs() < 1e-12);
        assert!((p.rules().holes.via_annular_ring_min_nm.to_mm_f64() - 0.05).abs() < 1e-12);
        assert!((p.rules().silkscreen.text_stroke_share - 0.15).abs() < 1e-12);
        // Every rule names where it comes from.
        assert!(p.entries().all(|(_, e)| !e.source.is_empty()));
        // It round-trips byte for byte through encode.
        assert_eq!(decode(&encode(&p)?)?, p);
        Ok(())
    }

    /// The JLCPCB examples check plated holes by JLCPCB's plated-hole rows,
    /// via holes by its via rows and unplated holes by its NPTH row (one
    /// hole rule held the via values for all three), copper to a plated
    /// hole at the recommended 0.35 mm rather than the 0.28 mm minimum, and
    /// the PTH annular ring at the recommended value rather than the
    /// absolute minimum (0.18 mm on 2 layers, 0.15 mm on 4). JLCPCB
    /// publishes no unplated hole-to-hole row: its pad hole spacing
    /// (0.45 mm) is read as covering unplated pad holes too, and the NPTH
    /// pad annular ring is its 0.45 mm row.
    #[test]
    fn the_jlcpcb_examples_split_holes_and_take_the_recommended_values() -> Result<()> {
        use sparksmith_core::rules::CopperObject::{NpthHole, Pad, PthHole, Track, ViaHole};
        let two = shipped_text("jlcpcb-2-layer.json")?;
        let four = shipped_text("jlcpcb-4-layer.json")?;
        // (file, PTH ring, PTH to track, via hole to track)
        for (text, ring, pth, via) in [(two, 0.25, 0.35, 0.2), (four, 0.2, 0.35, 0.2)] {
            let p = decode(text.as_bytes())?;
            assert!(p.entries().all(|(_, e)| !e.source.is_empty()), "{}", p.id);
            let r = p.rules();
            let c = &r.copper.clearance;
            assert_eq!(
                r.holes.pth_annular_ring_min_nm.to_mm_f64(),
                ring,
                "{}",
                p.id
            );
            assert_eq!(c.get(PthHole, Track), pth, "{}", p.id);
            assert_eq!(c.get(ViaHole, Track), via, "{}", p.id);
            assert_eq!(c.get(ViaHole, ViaHole), 0.2, "{}", p.id);
            assert_eq!(c.get(PthHole, PthHole), 0.45, "{}", p.id);
            assert_eq!(c.get(ViaHole, PthHole), 0.45, "{}", p.id);
            assert_eq!(c.get(NpthHole, Track), 0.2, "{}", p.id);
            assert_eq!(c.get(NpthHole, Pad), 0.2, "{}", p.id);
            for hole in [ViaHole, PthHole, NpthHole] {
                assert_eq!(c.get(NpthHole, hole), 0.45, "{}", p.id);
            }
            assert_eq!(
                r.holes.npth_annular_ring_min_nm.to_mm_f64(),
                0.45,
                "{}",
                p.id
            );
        }
        Ok(())
    }

    /// The JLCPCB examples offer the choices JLCPCB publishes other limits
    /// for. At their defaults the rules are the files' own values (what
    /// boards pinned before the options existed), and every choice is
    /// sourced: the absolute minimum PTH ring (0.18 mm on 2 layers, 0.15 mm
    /// on 4) and PTH to copper (0.28 mm; 0.3 mm on 4 layers, the inner
    /// layers' row), the black and white mask's 0.13 mm bridge and the
    /// 0.1 mm drill.
    #[test]
    fn the_jlcpcb_options_give_the_published_limits_and_default_to_the_old_values() -> Result<()> {
        use sparksmith_core::rules::CopperObject::{PthHole, Track};
        for (name, ring, pth, space_2oz) in [
            ("jlcpcb-2-layer.json", 0.18, 0.28, 0.16),
            ("jlcpcb-4-layer.json", 0.15, 0.3, 0.15),
        ] {
            let text = shipped_text(name)?;
            let p = decode(text.as_bytes())?;
            let mut bare: serde_json::Value = serde_json::from_str(&text)?;
            if let Some(o) = bare["fab_profile"].as_object_mut() {
                o.remove("options");
            }
            if let Some(rules) = bare["fab_profile"]["rules"].as_object_mut() {
                for rule in rules.values_mut().filter_map(|r| r.as_object_mut()) {
                    rule.remove("cases");
                }
            }
            // The defaults give the base values, except the smallest drill:
            // the recommended one is JLCPCB's preferred 0.2 mm via hole.
            let mut base = decode(&serde_json::to_vec(&bare)?)?.rules().clone();
            assert_eq!(base.holes.drill_min_nm.to_mm_f64(), 0.15, "{name}");
            base.holes.drill_min_nm = sparksmith_core::units::Nm::from_mm_f64_rounded(0.2)?;
            assert_eq!(p.rules(), &base, "{name}");
            assert!(p.options().iter().all(|o| !o.source.is_empty()), "{name}");
            for option in p.options() {
                for choice in &option.choices {
                    let one = [(option.id.clone(), choice.id.clone())]
                        .into_iter()
                        .collect();
                    let chosen = choose(&p, &one)?;
                    for key in sparksmith_core::rules::RuleKey::all() {
                        if key.is_hdi() {
                            continue;
                        }
                        let (_, source) = chosen.active(key).ok_or_else(|| {
                            Error::Invalid(format!("{name}: {} has no entry", key.name()))
                        })?;
                        assert!(!source.is_empty(), "{name}: {}", key.name());
                    }
                }
            }
            let pick = |o: &str, c: &str| {
                p.with_choices(&[(o.to_owned(), c.to_owned())].into_iter().collect())
            };
            let min = pick("limits", "minimum")?;
            assert_eq!(
                min.rules().holes.pth_annular_ring_min_nm.to_mm_f64(),
                ring,
                "{name}"
            );
            assert_eq!(
                min.rules().copper.clearance.get(PthHole, Track),
                pth,
                "{name}"
            );
            for (colour, web) in [("black", 0.13), ("white", 0.13), ("red", 0.1)] {
                let p = p.with_board_setting(BoardSetting::MaskColour, colour)?;
                assert_eq!(
                    p.rules().mask.web_min_nm.to_mm_f64(),
                    web,
                    "{name}: {colour}"
                );
            }
            assert_eq!(
                pick("drill", "microvia")?
                    .rules()
                    .holes
                    .drill_min_nm
                    .to_mm_f64(),
                0.1
            );
            assert_eq!(min.rules().holes.drill_min_nm.to_mm_f64(), 0.15, "{name}");
            let heavy = pick("copper_weight", "2oz")?;
            assert_eq!(heavy.outer_copper_um(), Some(70.0), "{name}");
            assert_eq!(
                heavy.rules().copper.track_width_min_nm.to_mm_f64(),
                space_2oz,
                "{name}"
            );
            assert_eq!(
                heavy.rules().holes.pth_annular_ring_min_nm.to_mm_f64(),
                0.254,
                "{name}"
            );
            assert_eq!(heavy.rules().mask.web_min_nm.to_mm_f64(), 0.2, "{name}");
        }
        Ok(())
    }

    /// `profile` with `one` chosen: an option that follows the board's mask
    /// colour takes the choice through the first colour it lists.
    fn choose(
        profile: &sparksmith_core::rules::RuleProfile,
        one: &std::collections::BTreeMap<String, String>,
    ) -> Result<sparksmith_core::rules::RuleProfile> {
        let follows = profile.following(BoardSetting::MaskColour);
        match follows.and_then(|o| one.get(&o.id).and_then(|c| o.choice(c))) {
            Some(choice) => {
                let colour = choice.mask_colours.first().cloned().unwrap_or_default();
                Ok(profile.with_board_setting(BoardSetting::MaskColour, &colour)?)
            }
            None => Ok(profile.with_choices(one)?),
        }
    }

    /// Every shipped profile's mask colour option follows the board's
    /// colour and lists only solder mask colours: every one but clear,
    /// which neither fabricator lists. Black takes the wider web each
    /// publishes for it.
    #[test]
    fn the_shipped_mask_colour_options_follow_the_board_colour() -> Result<()> {
        use sparksmith_core::model::MaskColour;
        for (name, green, black) in [
            ("jlcpcb-2-layer.json", 0.1, 0.13),
            ("jlcpcb-4-layer.json", 0.1, 0.13),
            ("pcbway-2-layer.json", 0.1016, 0.1143),
            ("pcbway-4-layer.json", 0.1016, 0.1143),
        ] {
            let p = decode(shipped_text(name)?.as_bytes())?;
            let option = p
                .following(BoardSetting::MaskColour)
                .ok_or_else(|| Error::Invalid(format!("{name}: no colour option")))?;
            let mut listed: Vec<&str> = option
                .choices
                .iter()
                .flat_map(|c| c.mask_colours.iter().map(String::as_str))
                .collect();
            assert!(
                listed.iter().all(|c| MaskColour::from_id(c).is_some()),
                "{name}: {listed:?}"
            );
            listed.sort_unstable();
            assert_eq!(
                listed,
                ["black", "blue", "green", "purple", "red", "white", "yellow"],
                "{name}"
            );
            assert_eq!(
                p.board_choice(BoardSetting::MaskColour, "clear"),
                Some(None)
            );
            let web = |colour: MaskColour| -> Result<f64> {
                Ok(p.with_board_setting(BoardSetting::MaskColour, colour.id())?
                    .rules()
                    .mask
                    .web_min_nm
                    .to_mm_f64())
            };
            assert_eq!(web(MaskColour::Green)?, green, "{name}");
            assert_eq!(web(MaskColour::Black)?, black, "{name}");
        }
        Ok(())
    }

    /// The PCBWay files are sourced and complete, and give PCBWay's
    /// published limits: copper to an unplated hole 0.2 mm normal and
    /// 0.15 mm minimum ("Normal" and "Min width between NP holes and
    /// copper"), the 1 oz PTH ring 0.2 mm normal and 0.15 mm minimum, and
    /// 2 oz its normal 0.21 mm under both. On 4 layers the inner-layer rows
    /// hold on every layer: spacing 0.127 mm (35 µm, 5 mil) and copper to a
    /// plated or via hole 0.1778 mm (the 4-layer isolation ring, 7 mil).
    #[test]
    fn the_pcbway_profiles_give_the_published_limits() -> Result<()> {
        use sparksmith_core::rules::CopperObject::{NpthHole, Pad, PthHole, Track};
        // (file, normal and minimum track spacing, copper to a plated hole)
        for (name, space, space_min, pth) in [
            ("pcbway-2-layer.json", 0.12, 0.1, 0.0),
            ("pcbway-4-layer.json", 0.127, 0.127, 0.1778),
        ] {
            let text = shipped_text(name)?;
            let p = decode(text.as_bytes())?;
            assert_eq!(p.source.publisher, "PCBWay", "{name}");
            assert_eq!(p.source.date, "2026-11-16", "{name}");
            assert_eq!(decode(&encode(&p)?)?, p, "{name}");
            assert!(p.options().iter().all(|o| !o.source.is_empty()), "{name}");
            for option in p.options() {
                for choice in &option.choices {
                    let one = [(option.id.clone(), choice.id.clone())]
                        .into_iter()
                        .collect();
                    let chosen = choose(&p, &one)?;
                    for key in sparksmith_core::rules::RuleKey::all() {
                        // It states no sizes of filled vias.
                        use sparksmith_core::rules::RuleKey::{CappedDrillMax, CappedDrillMin};
                        if matches!(key, CappedDrillMin | CappedDrillMax) || key.is_hdi() {
                            assert!(chosen.active(key).is_none(), "{name}: {}", key.name());
                            continue;
                        }
                        let (_, source) = chosen.active(key).ok_or_else(|| {
                            Error::Invalid(format!("{name}: {} has no entry", key.name()))
                        })?;
                        assert!(!source.is_empty(), "{name}: {}", key.name());
                    }
                }
            }
            let pick = |pairs: &[(&str, &str)]| {
                p.with_choices(
                    &pairs
                        .iter()
                        .map(|(o, c)| ((*o).to_owned(), (*c).to_owned()))
                        .collect(),
                )
            };
            for (r, npth, ring, gap) in [
                (p.rules().clone(), 0.2, 0.2, space),
                (
                    pick(&[("limits", "minimum")])?.rules().clone(),
                    0.15,
                    0.15,
                    space_min,
                ),
            ] {
                let c = &r.copper.clearance;
                assert_eq!(c.get(NpthHole, Pad), npth, "{name}");
                assert_eq!(c.get(NpthHole, Track), npth, "{name}");
                assert_eq!(r.holes.pth_annular_ring_min_nm.to_mm_f64(), ring, "{name}");
                assert_eq!(c.get(Track, Track), gap, "{name}");
                assert_eq!(c.get(PthHole, Track), pth, "{name}");
            }
            let heavy = pick(&[("limits", "minimum"), ("copper_weight", "2oz")])?;
            assert_eq!(heavy.outer_copper_um(), Some(70.0), "{name}");
            assert_eq!(
                heavy.rules().holes.pth_annular_ring_min_nm.to_mm_f64(),
                0.21,
                "{name}"
            );
            assert_eq!(
                heavy.rules().copper.track_width_min_nm.to_mm_f64(),
                0.13,
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn save_list_rename_delete_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = library_in(dir.path().join(PROFILES_DIR))?;
        assert_eq!(
            library.list()?,
            Listing {
                builtins: library.builtins()?,
                ..Listing::default()
            },
            "missing folder: only the shipped profiles"
        );
        let fab = user("Example Fab 5 mil")?;
        let stored = library.save_as(&fab, "Example Fab 5 mil")?;
        assert_eq!(stored.id, "example-fab-5-mil");
        assert_eq!(library.get(&stored.id)?, stored);
        // A second save of the same name is refused: names stay distinct.
        assert!(library.save_as(&fab, "example fab 5 MIL").is_err());
        let other = library.save_as(&fab, "Second")?;
        assert_eq!(
            library
                .list()?
                .profiles
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["Example Fab 5 mil", "Second"]
        );
        let renamed = library.rename(&other.id, "Alpha house")?;
        assert_eq!(renamed.id, other.id, "a rename keeps the id");
        assert_eq!(library.list()?.profiles[0].name, "Alpha house");
        library.delete(&other.id)?;
        assert_eq!(
            library.delete(&other.id).map_err(|e| e.code()),
            Err("not_found")
        );
        assert_eq!(library.list()?.profiles, vec![stored]);
        Ok(())
    }

    #[test]
    fn bad_ids_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = library_in(dir.path().to_path_buf())?;
        let mut p = user("x")?;
        p.id = "../escape".into();
        assert!(library.create(&p).is_err(), "path in id");
        assert!(library.get("../escape").is_err());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0, "nothing written");
        Ok(())
    }

    #[test]
    fn a_profile_without_a_source_or_rule_is_refused() -> Result<()> {
        let mut value: serde_json::Value =
            serde_json::from_str(&shipped_text("jlcpcb-2-layer.json")?)?;
        value["fab_profile"]["source"]["date"] = "11.11.2026".into();
        assert!(decode(&serde_json::to_vec(&value)?).is_err(), "date");
        let mut value: serde_json::Value =
            serde_json::from_str(&shipped_text("jlcpcb-2-layer.json")?)?;
        value["fab_profile"]["source"]["publisher"] = "".into();
        assert!(decode(&serde_json::to_vec(&value)?).is_err(), "publisher");
        let mut value: serde_json::Value =
            serde_json::from_str(&shipped_text("jlcpcb-2-layer.json")?)?;
        if let Some(rules) = value["fab_profile"]["rules"].as_object_mut() {
            rules.remove("drill_min");
        }
        let missing = decode(&serde_json::to_vec(&value)?).map_err(|e| e.to_string());
        assert!(
            missing
                .as_ref()
                .is_err_and(|e| e.contains("does not set drill_min")),
            "{missing:?}"
        );
        Ok(())
    }

    #[test]
    fn export_then_import_keeps_rules_and_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = library_in(dir.path().join(PROFILES_DIR))?;
        let fab = library.save_as(&user("Fab")?, "Fab")?;
        let file = dir.path().join("fab.json");
        export(&fab, &file)?;
        assert!(export(&fab, &file).is_err(), "never overwrites");
        assert!(
            export(&fab, &dir.path().join("fab.txt")).is_err(),
            "extension"
        );
        // Importing it next to itself gets a fresh id and a free name.
        let imported = library.import(&file)?;
        assert_eq!(imported.rules(), fab.rules());
        assert_eq!(imported.source, fab.source);
        assert_eq!(imported.id, "fab-2");
        assert_eq!(imported.name, "Fab (2)");
        Ok(())
    }

    #[test]
    fn damaged_unsupported_and_misnamed_files_are_reported_not_dropped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = library_in(dir.path().to_path_buf())?;
        let good = library.save_as(&user("Good")?, "Good")?;
        std::fs::write(dir.path().join("broken.json"), "{\"format\":1")?;
        let mut newer =
            String::from_utf8(encode(&user("New")?)?).map_err(|e| Error::Invalid(e.to_string()))?;
        newer = newer.replacen("\"format\": 1", "\"format\": 2", 1);
        std::fs::write(dir.path().join("new.json"), &newer)?;
        std::fs::write(dir.path().join("other.json"), encode(&user("Elsewhere")?)?)?;
        std::fs::write(dir.path().join("notes.txt"), "not a profile")?;
        let listing = library.list()?;
        assert_eq!(listing.profiles, vec![good]);
        let mut problems: Vec<_> = listing
            .problems
            .iter()
            .filter_map(|p| p.file.file_name()?.to_str().map(str::to_owned))
            .collect();
        problems.sort();
        assert_eq!(problems, ["broken.json", "new.json", "other.json"]);
        assert_eq!(
            read_profile_file(&dir.path().join("new.json")).map_err(|e| e.code()),
            Err("unsupported")
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.json"))?,
            newer,
            "never rewritten"
        );
        // Oversized input is refused before parsing.
        let huge = vec![b' '; MAX_PROFILE_FILE_BYTES + 1];
        assert_eq!(decode(&huge).map_err(|e| e.code()), Err("limit_exceeded"));
        Ok(())
    }

    #[test]
    fn a_new_board_takes_the_choice_else_the_default_else_the_builtin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = library_in(dir.path().to_path_buf())?;
        let a = library.save_as(&jlcpcb()?, "Fab A")?;
        let b = library.save_as(&jlcpcb()?, "Fab B")?;
        assert_eq!(for_new_board(&library, Some(&a.id), Some(&b.id))?, a);
        assert_eq!(for_new_board(&library, None, Some(&b.id))?, b);
        let standard = decode(shipped_text("standard.json")?.as_bytes())?;
        assert_eq!(for_new_board(&library, None, None)?, standard);
        // A default that is gone or damaged is refused by name, and only a
        // window starts on the shipped one, saying so.
        let shown =
            |default: Option<&str>| for_new_board_shown(&library, Ok(default.map(str::to_owned)));
        assert_eq!(shown(None)?, (standard.clone(), None));
        assert_eq!(shown(Some(&b.id))?, (b.clone(), None));
        std::fs::write(dir.path().join("broken.json"), "{")?;
        for (id, says) in [
            ("gone", "‘gone’ is no longer among your fab profiles"),
            ("broken", "‘broken’ could not be read"),
        ] {
            let refused = for_new_board(&library, None, Some(id));
            assert!(refused.is_err(), "{id}");
            if id == "gone" {
                assert!(refused.is_err_and(|e| e.to_string().contains("gone")));
            }
            let (profile, said) = shown(Some(id))?;
            assert_eq!(profile, standard, "{id}");
            let said = said.unwrap_or_default();
            assert!(
                said.contains(says) && said.contains("starts on Standard"),
                "{said}"
            );
        }
        let unreadable = for_new_board_shown(&library, Err(Error::Invalid("bad".into())))?;
        assert_eq!(unreadable.0, standard);
        assert!(unreadable.1.is_some_and(|said| said.contains("settings")));
        // A damaged copy of the shipped default itself is no different.
        std::fs::write(dir.path().join("standard.json"), "{")?;
        assert!(for_new_board(&library, None, None).is_err());
        let (profile, said) = shown(None)?;
        assert_eq!(profile, standard);
        assert!(said.is_some_and(|said| said.contains("‘standard’")));
        std::fs::remove_file(dir.path().join("standard.json"))?;
        assert_eq!(
            for_new_board(&library, Some("jlcpcb-4-layer"), None)?.name,
            "JLCPCB 4-layer"
        );
        assert!(for_new_board(&library, Some("no-such"), None).is_err());
        Ok(())
    }

    /// The sourced JLCPCB and PCBWay files ship, are listed after the
    /// user's profiles and read-only; a user profile with a shipped profile's id
    /// takes its place in the listing and in `get`. The shipped default is
    /// data, and no fabricator's.
    #[test]
    fn builtins_are_listed_read_only_and_a_user_profile_replaces_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = library_in(dir.path().join(PROFILES_DIR))?;
        let all = library.builtins()?;
        let all_ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        assert!(all.len() >= 5, "{all_ids:?}");
        for core_id in [
            "jlcpcb-2-layer",
            "jlcpcb-4-layer",
            "pcbway-2-layer",
            "pcbway-4-layer",
            "standard",
        ] {
            assert!(
                all_ids.contains(&core_id),
                "missing core shipped profile {core_id}: {all_ids:?}"
            );
        }
        assert!(
            all.iter()
                .filter(|p| p.id != "standard")
                .all(|p| !p.source.publisher.is_empty())
        );
        assert_eq!(library.default_id()?, "standard");
        let default = "jlcpcb-2-layer";
        assert_eq!(library.get(default)?, jlcpcb()?);
        // Read-only: no rename or delete, and no file is written.
        assert!(library.rename(default, "Mine").is_err());
        assert!(library.delete(default).is_err());
        assert!(!library.dir().exists());
        // A saved copy is the user's own.
        let copy = library.save_as(&jlcpcb()?, "JLCPCB copy")?;
        assert_eq!(library.list()?.builtins.len(), all.len());
        assert_eq!(library.list()?.profiles, vec![copy]);
        // An import of the same file keeps its id and replaces the shipped one.
        let mut edited = jlcpcb()?;
        edited.name = "JLCPCB house rules".into();
        export(&edited, &dir.path().join("house.json"))?;
        let imported = library.import(&dir.path().join("house.json"))?;
        assert_eq!(imported.id, default);
        let listing = library.list()?;
        assert_eq!(listing.builtins.len(), all.len() - 1);
        assert!(!listing.builtins.iter().any(|p| p.id == default));
        assert_eq!(library.get(default)?.name, "JLCPCB house rules");
        // Deleting the user's copy brings the shipped one back.
        library.delete(default)?;
        assert_eq!(library.get(default)?, jlcpcb()?);
        Ok(())
    }

    #[test]
    fn slugs_and_ids() {
        assert_eq!(slug("Fine 4/4 — Fab X"), "fine-4-4-fab-x");
        assert_eq!(slug("///"), "profile");
        assert!(slug(&"a".repeat(200)).len() <= MAX_ID);
        assert!(valid_id("std-6-6"));
        assert!(!valid_id("Std"));
        assert!(!valid_id("-a"));
        assert!(!valid_id(""));
    }
}
