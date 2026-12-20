//! Static sites: upload an HTML file or an archive of a site and serve it on a
//! domain.
//!
//! A site is an ordinary app whose "program" is `aegis-daemon static-serve`, so
//! domains, TLS, releases, rollbacks, health checks, logs and resource limits all
//! work as they do for any other app. Each upload replaces the app's source
//! folder, then queues a deployment.

use crate::{
    ControlError, ControlPlane, ControlResult, DeployRequest, ProjectState, RegisterProject,
};
use aegis_types::{DeploymentId, ProjectId};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The largest upload, as sent.
pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;
/// The most a site may unpack to.
const MAX_UNPACKED_BYTES: u64 = 200 * 1024 * 1024;
const MAX_FILES: usize = 10_000;
/// Where the site's files live inside a release (the release's other files,
/// such as its `aegis.toml`, are never served).
pub const SITE_DIR: &str = "site";

/// What `publish_site` was asked to do.
pub struct SiteUpload {
    /// An existing site to update; `None` creates one named `name`.
    pub project: Option<ProjectId>,
    pub name: String,
    /// A domain to serve it on (new sites only).
    pub domain: Option<String>,
    /// The uploaded file's name; its extension says what it is.
    pub file_name: String,
    pub bytes: Vec<u8>,
}

/// Whether the app serves an uploaded static site.
pub fn is_static_site(project: &ProjectState) -> bool {
    project
        .settings
        .start_command
        .as_deref()
        .is_some_and(|c| c.contains("static-serve"))
}

impl ControlPlane {
    fn sites_dir(&self, project_id: ProjectId) -> PathBuf {
        self.inner
            .settings
            .data_dir
            .join("sites")
            .join(project_id.to_string())
    }

    /// Unpacks an upload as the site's source and deploys it.
    pub async fn publish_site(
        &self,
        req: SiteUpload,
    ) -> ControlResult<(ProjectState, DeploymentId)> {
        if req.bytes.is_empty() {
            return Err(ControlError::InvalidArgument("The upload is empty".into()));
        }
        if req.bytes.len() > MAX_UPLOAD_BYTES {
            return Err(ControlError::InvalidArgument(format!(
                "The upload is larger than {} MiB",
                MAX_UPLOAD_BYTES / 1024 / 1024
            )));
        }
        let existing = match req.project {
            Some(id) => Some(
                self.inner
                    .projection
                    .get_project(&id)
                    .ok_or_else(|| ControlError::NotFound(format!("Unknown project {id}")))?,
            ),
            None => None,
        };
        if let Some(project) = &existing {
            if !is_static_site(project) {
                return Err(ControlError::FailedPrecondition(format!(
                    "'{}' is not a static site",
                    project.name
                )));
            }
        }
        let id = existing.as_ref().map_or_else(ProjectId::new, |p| p.id);
        let root = self.sites_dir(id);
        let fresh = root.join("incoming");
        let current = root.join("current");

        // Unpack first: a bad upload must not touch a working site.
        let files = bytes_to_site(&req.file_name, &req.bytes)?;
        let _ = std::fs::remove_dir_all(&fresh);
        let write = || -> anyhow::Result<()> {
            let site = fresh.join(SITE_DIR);
            std::fs::create_dir_all(&site)?;
            for (path, data) in &files {
                let target = site.join(path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(target, data)?;
            }
            Ok(())
        };
        if let Err(e) = write() {
            let _ = std::fs::remove_dir_all(&fresh);
            return Err(ControlError::Internal(e));
        }
        // Swap it in.
        let old = root.join("previous");
        let _ = std::fs::remove_dir_all(&old);
        if current.exists() {
            std::fs::rename(&current, &old).map_err(|e| ControlError::Internal(e.into()))?;
        }
        std::fs::rename(&fresh, &current).map_err(|e| ControlError::Internal(e.into()))?;
        let _ = std::fs::remove_dir_all(&old);

        let project = match existing {
            Some(p) => p,
            None => {
                if req.name.trim().is_empty() {
                    return Err(ControlError::InvalidArgument("Give the site a name".into()));
                }
                let project = self
                    .register_project(RegisterProject {
                        project_id: Some(id),
                        name: req.name.trim().to_string(),
                        repository_url: String::new(),
                        branch: "main".into(),
                        runtime: None,
                        source_dir: Some(current.clone()),
                        source_subdir: None,
                    })
                    .await?;
                if let Some(domain) = req
                    .domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                {
                    self.map_domain(project.id, domain, "acme", None, None)
                        .await?;
                }
                project
            }
        };
        // Always (re)assert how it runs: the daemon may have moved since.
        let exe = std::env::current_exe()
            .map(|p| {
                p.to_string_lossy()
                    .trim_end_matches(" (deleted)")
                    .to_string()
            })
            .unwrap_or_else(|_| "aegis-daemon".into());
        let mut settings = project.settings.clone();
        settings.start_command = Some(format!("\"{exe}\" static-serve --root {SITE_DIR}"));
        settings.build_command = None;
        settings.install_command = None;
        // Aegis moves this port to the one it allocates for each release.
        settings.port = Some(3000);
        settings.health_check_url = Some("http://127.0.0.1:3000/".into());
        let project = self.update_project_settings(project.id, settings).await?;
        let deployment = self
            .queue_deployment(DeployRequest {
                project_id: project.id,
                branch: None,
                strategy: None,
                source_dir: None,
                repository_url: None,
                commit: None,
                version: None,
                trigger: "site-upload".into(),
            })
            .await?;
        self.record(
            "SiteUploaded",
            serde_json::json!({
                "project_id": project.id.to_string(),
                "files": files.len(),
                "bytes": files.iter().map(|(_, d)| d.len() as u64).sum::<u64>(),
            }),
        )
        .await?;
        Ok((project, deployment))
    }
}

/// The files of an upload as (relative path, contents), checked.
pub fn bytes_to_site(file_name: &str, bytes: &[u8]) -> ControlResult<Vec<(PathBuf, Vec<u8>)>> {
    let lower = file_name.to_ascii_lowercase();
    let bad = |m: String| ControlError::InvalidArgument(m);
    let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        files.push((PathBuf::from("index.html"), bytes.to_vec()));
    } else if lower.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|e| bad(format!("Not a valid .zip file: {e}")))?;
        if zip.len() > MAX_FILES {
            return Err(bad(format!("More than {MAX_FILES} files")));
        }
        let mut total = 0u64;
        for i in 0..zip.len() {
            let mut entry = zip
                .by_index(i)
                .map_err(|e| bad(format!("Unreadable .zip entry: {e}")))?;
            if entry.is_dir() {
                continue;
            }
            if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
                return Err(bad("The archive contains a symbolic link".into()));
            }
            let path = clean_path(entry.name())?;
            total += entry.size();
            if total > MAX_UNPACKED_BYTES {
                return Err(bad("The site unpacks to more than 200 MiB".into()));
            }
            let mut data = Vec::with_capacity(entry.size() as usize);
            (&mut entry)
                .take(MAX_UNPACKED_BYTES)
                .read_to_end(&mut data)
                .map_err(|e| bad(format!("Unreadable .zip entry: {e}")))?;
            files.push((path, data));
        }
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        let mut total = 0u64;
        for entry in archive
            .entries()
            .map_err(|e| bad(format!("Not a valid .tar.gz file: {e}")))?
        {
            let mut entry = entry.map_err(|e| bad(format!("Unreadable archive entry: {e}")))?;
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                continue;
            }
            if !kind.is_file() {
                return Err(bad(
                    "The archive contains something other than files and folders (a link or device)".into(),
                ));
            }
            if files.len() >= MAX_FILES {
                return Err(bad(format!("More than {MAX_FILES} files")));
            }
            let path = clean_path(
                &entry
                    .path()
                    .map_err(|e| bad(e.to_string()))?
                    .to_string_lossy(),
            )?;
            total += entry.size();
            if total > MAX_UNPACKED_BYTES {
                return Err(bad("The site unpacks to more than 200 MiB".into()));
            }
            let mut data = Vec::with_capacity(entry.size() as usize);
            (&mut entry)
                .take(MAX_UNPACKED_BYTES)
                .read_to_end(&mut data)
                .map_err(|e| bad(format!("Unreadable archive entry: {e}")))?;
            files.push((path, data));
        }
    } else {
        return Err(bad(
            "Upload an .html file, or a .zip or .tar.gz archive of the site".into(),
        ));
    }
    // A single top-level folder (how archives are usually made) is the site root.
    if let Some(first) = files.first().and_then(|(p, _)| p.components().next()) {
        let first = first.as_os_str().to_os_string();
        if files.iter().all(|(p, _)| {
            p.components().count() > 1
                && p.components().next().map(|c| c.as_os_str()) == Some(first.as_os_str())
        }) {
            for (p, _) in &mut files {
                *p = p.components().skip(1).collect();
            }
        }
    }
    if !files.iter().any(|(p, _)| p == Path::new("index.html")) {
        return Err(bad(
            "The site needs an index.html at its top level (or inside one folder)".into(),
        ));
    }
    if files.is_empty() {
        return Err(bad("The archive has no files".into()));
    }
    Ok(files)
}

/// A relative path inside the site, or an error for anything that could escape it.
fn clean_path(raw: &str) -> ControlResult<PathBuf> {
    let raw = raw.replace('\\', "/");
    let mut out = PathBuf::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(ControlError::InvalidArgument(format!(
                    "'{raw}' tries to leave the site folder"
                )))
            }
            p if p.contains(':') || p.chars().any(|c| c.is_control()) => {
                return Err(ControlError::InvalidArgument(format!(
                    "'{raw}' is not a valid file name"
                )))
            }
            p => out.push(p),
        }
    }
    if out.components().any(|c| !matches!(c, Component::Normal(_))) || out.as_os_str().is_empty() {
        return Err(ControlError::InvalidArgument(format!(
            "'{raw}' is not a valid file name"
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_html_file_becomes_the_index() {
        let files = bytes_to_site("page.html", b"<h1>hi</h1>").unwrap();
        assert_eq!(
            files,
            vec![(PathBuf::from("index.html"), b"<h1>hi</h1>".to_vec())]
        );
    }

    #[test]
    fn archives_lose_their_single_top_folder_and_need_an_index() {
        let tgz = aegis_update_free_tar(&[("site/index.html", b"x"), ("site/css/a.css", b"y")]);
        let files = bytes_to_site("s.tar.gz", &tgz).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|(p, _)| p.to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(names, ["index.html", "css/a.css"]);
        let no_index = aegis_update_free_tar(&[("a.txt", b"x")]);
        assert!(bytes_to_site("s.tgz", &no_index).is_err());
    }

    #[test]
    fn paths_that_escape_are_refused() {
        for bad in ["../x", "a/../../x", "/etc/passwd", "C:/x", "a/b\0c"] {
            let cleaned = clean_path(bad);
            // An absolute path is made relative; everything else is refused.
            if bad == "/etc/passwd" {
                assert_eq!(cleaned.unwrap(), PathBuf::from("etc/passwd"));
            } else {
                assert!(cleaned.is_err(), "{bad}");
            }
        }
        assert!(bytes_to_site("x.exe", b"MZ").is_err());
        assert!(bytes_to_site("x.zip", b"not a zip").is_err());
    }

    fn aegis_update_free_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut out = Vec::new();
        let mut gz = flate2::write::GzEncoder::new(&mut out, flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar).unwrap();
        gz.finish().unwrap();
        out
    }
}
