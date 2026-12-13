use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rmcp::handler::server::skill_catalog::SkillCatalog;
use rmcp::model::{
    CacheScope, GetSkillResult, ListSkillsResult, ReadResourceDirectoryResult, ReadResourceResult,
    Resource, ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources,
};
use rmcp::ErrorData;

use crate::error::{Result as AppResult, SyndicrateError};

/// Cache freshness hint (5 minutes) advertised on skills extension responses.
pub const SKILL_CACHE_TTL_MS: u64 = 300_000;

const MARKDOWN_MIME_TYPE: &str = "text/markdown";

const BUILTIN_SKILLS: &[(&str, &[u8])] = &[
    (
        "digest-creation",
        include_bytes!("../skills/digest-creation/SKILL.md"),
    ),
    (
        "full-text-search",
        include_bytes!("../skills/full-text-search/SKILL.md"),
    ),
    (
        "podcast-discovery",
        include_bytes!("../skills/podcast-discovery/SKILL.md"),
    ),
    (
        "rss-feed-management",
        include_bytes!("../skills/rss-feed-management/SKILL.md"),
    ),
];

/// In-memory catalog of MCP skills (SEP-2640), backed either by `rmcp`'s
/// `SkillCatalog` (when loading from `SYNDICRATE_SKILLS_DIR`) or the
/// compile-time embedded built-in skills.
#[derive(Debug)]
pub enum SkillRegistry {
    Filesystem(SkillCatalog),
    Embedded(EmbeddedSkills),
}

impl SkillRegistry {
    /// Load the compile-time embedded default skills.
    pub fn builtin() -> Self {
        Self::Embedded(EmbeddedSkills::load())
    }

    /// Load skills from `dir` using `rmcp::handler::server::skill_catalog::SkillCatalog`.
    pub fn from_dir(dir: impl Into<PathBuf>) -> AppResult<Self> {
        let catalog = SkillCatalog::from_dir(dir)
            .map_err(|err| SyndicrateError::Store(format!("failed to load skills: {err}")))?;
        Ok(Self::Filesystem(catalog))
    }

    /// Load skills from `dir` if provided, otherwise fall back to embedded defaults.
    pub fn from_optional_dir(dir: Option<&Path>) -> AppResult<Self> {
        match dir {
            Some(path) => Self::from_dir(path),
            None => Ok(Self::builtin()),
        }
    }

    /// Number of loaded skills.
    pub fn len(&self) -> usize {
        match self {
            Self::Filesystem(catalog) => catalog.skills().len(),
            Self::Embedded(embedded) => embedded.skills.len(),
        }
    }

    /// Returns `true` when zero skills are loaded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Answer `skills/list` with SEP-2549 caching hints.
    pub fn list_skills(&self) -> ListSkillsResult {
        let mut result = match self {
            Self::Filesystem(catalog) => catalog.list_skills(),
            Self::Embedded(embedded) => ListSkillsResult::with_all_items(embedded.skills.clone()),
        };
        result.ttl_ms = Some(SKILL_CACHE_TTL_MS);
        result.cache_scope = Some(CacheScope::Public);
        result
    }

    /// Answer `skills/get` for a single skill URI with SEP-2549 caching hints.
    pub fn get_skill(&self, uri: &str) -> std::result::Result<GetSkillResult, ErrorData> {
        let result = match self {
            Self::Filesystem(catalog) => catalog.get_skill(uri)?,
            Self::Embedded(embedded) => embedded
                .skills
                .iter()
                .find(|skill| skill.uri == uri)
                .map(|skill| GetSkillResult::new(skill.clone()))
                .ok_or_else(|| ErrorData::invalid_params(format!("unknown skill {uri}"), None))?,
        };
        Ok(result
            .with_ttl_ms(SKILL_CACHE_TTL_MS)
            .with_cache_scope(CacheScope::Public))
    }

    /// Top-level `SKILL.md` resources for `resources/list`.
    pub fn resources(&self) -> Vec<Resource> {
        match self {
            Self::Filesystem(catalog) => catalog.resources(),
            Self::Embedded(embedded) => embedded.listed.clone(),
        }
    }

    /// Serve a pre-indexed `skill://` resource from memory (immune to path traversal).
    pub fn read_resource(&self, uri: &str) -> Option<ReadResourceResult> {
        let mut result = match self {
            Self::Filesystem(catalog) => catalog.read_resource(uri)?,
            Self::Embedded(embedded) => {
                let text = embedded.files.get(uri)?;
                let content = ResourceContents::text(*text, uri).with_mime_type(MARKDOWN_MIME_TYPE);
                ReadResourceResult::new(vec![content])
            }
        };
        result.ttl_ms = Some(SKILL_CACHE_TTL_MS);
        result.cache_scope = Some(CacheScope::Public);
        Some(result)
    }

    /// Answer `resources/directory/read` for a skill directory URI.
    pub fn read_resource_directory(
        &self,
        uri: &str,
    ) -> std::result::Result<ReadResourceDirectoryResult, ErrorData> {
        let mut result = match self {
            Self::Filesystem(catalog) => catalog.read_resource_directory(uri)?,
            Self::Embedded(embedded) => embedded
                .directories
                .get(uri)
                .map(|children| ReadResourceDirectoryResult::with_all_items(children.clone()))
                .ok_or_else(|| {
                    ErrorData::invalid_params(format!("not a directory: {uri}"), None)
                })?,
        };
        result.ttl_ms = Some(SKILL_CACHE_TTL_MS);
        result.cache_scope = Some(CacheScope::Public);
        Ok(result)
    }
}

/// Compile-time embedded built-in skills matching `SkillCatalog`'s exact wire representation.
#[derive(Debug)]
pub struct EmbeddedSkills {
    skills: Vec<Skill>,
    listed: Vec<Resource>,
    files: HashMap<String, &'static str>,
    directories: HashMap<String, Vec<Resource>>,
}

impl EmbeddedSkills {
    fn load() -> Self {
        let mut skills = Vec::with_capacity(BUILTIN_SKILLS.len());
        let mut listed = Vec::with_capacity(BUILTIN_SKILLS.len());
        let mut files = HashMap::with_capacity(BUILTIN_SKILLS.len());
        let mut directories = HashMap::with_capacity(BUILTIN_SKILLS.len());

        for (dir_name, raw_bytes) in BUILTIN_SKILLS {
            let text =
                std::str::from_utf8(raw_bytes).expect("built-in SKILL.md must be valid UTF-8");
            let frontmatter =
                parse_frontmatter(text).expect("built-in SKILL.md must have valid frontmatter");
            assert_eq!(
                frontmatter.name, *dir_name,
                "built-in skill folder name must match frontmatter name"
            );

            let uri = format!("skill://{dir_name}/SKILL.md");
            let resource = SkillResource::from_bytes(&uri, raw_bytes);
            let skill = Skill::new(
                &uri,
                frontmatter.clone(),
                SkillResources::Files(vec![resource]),
            );
            skill.validate().expect("built-in skill must be valid");

            let size = raw_bytes.len() as u64;
            listed.push(
                Resource::new(&uri, &frontmatter.name)
                    .with_description(&frontmatter.description)
                    .with_mime_type(MARKDOWN_MIME_TYPE)
                    .with_size(size),
            );
            files.insert(uri.clone(), text);
            directories.insert(
                format!("skill://{dir_name}"),
                vec![Resource::new(uri, "SKILL.md")
                    .with_mime_type(MARKDOWN_MIME_TYPE)
                    .with_size(size)],
            );
            skills.push(skill);
        }

        skills.sort_by(|a, b| a.uri.cmp(&b.uri));
        listed.sort_by(|a, b| a.uri.cmp(&b.uri));

        Self {
            skills,
            listed,
            files,
            directories,
        }
    }
}

fn parse_frontmatter(text: &str) -> std::result::Result<SkillFrontmatter, String> {
    let mut lines = text.split_inclusive('\n');
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("SKILL.md does not start with a --- frontmatter block".into());
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut extra: Vec<(String, String)> = Vec::new();
    let mut closed = false;

    for line in lines {
        let trimmed = line.trim_end();
        if trimmed == "---" {
            closed = true;
            break;
        }
        let line_trimmed = trimmed.trim();
        if line_trimmed.is_empty() || line_trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = line_trimmed.split_once(':') {
            let key = key.trim();
            let val = strip_matching_quotes(val.trim()).to_string();
            match key {
                "name" => name = Some(val),
                "description" => description = Some(val),
                other => extra.push((other.to_string(), val)),
            }
        }
    }

    if !closed {
        return Err("SKILL.md frontmatter has no closing ---".into());
    }

    let name = name.ok_or_else(|| "SKILL.md frontmatter missing 'name'".to_string())?;
    let description =
        description.ok_or_else(|| "SKILL.md frontmatter missing 'description'".to_string())?;

    let mut frontmatter = SkillFrontmatter::new(name, description);
    for (key, val) in extra {
        frontmatter = frontmatter.with_field(key, serde_json::Value::String(val));
    }
    Ok(frontmatter)
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rmcp::model::{validate_skills, ErrorCode, SkillResources};

    use super::*;

    #[test]
    fn builtin_skills_are_valid_and_verify_integrity() {
        let registry = SkillRegistry::builtin();
        assert_eq!(registry.len(), 4);
        assert!(!registry.is_empty());

        let list_res = registry.list_skills();
        assert_eq!(list_res.ttl_ms, Some(SKILL_CACHE_TTL_MS));
        assert_eq!(list_res.cache_scope, Some(CacheScope::Public));
        validate_skills(&list_res.skills).expect("built-in skills must pass spec validation");

        for skill in &list_res.skills {
            let fetched = registry
                .get_skill(&skill.uri)
                .expect("get_skill must find listed skill");
            assert_eq!(fetched.skill, *skill);
            assert_eq!(fetched.ttl_ms, Some(SKILL_CACHE_TTL_MS));
            assert_eq!(fetched.cache_scope, Some(CacheScope::Public));

            let SkillResources::Files(entries) = &skill.resources else {
                panic!("built-in skills should have static file manifests");
            };
            for entry in entries {
                let read = registry
                    .read_resource(&entry.uri)
                    .expect("manifest file must be readable");
                assert_eq!(read.ttl_ms, Some(SKILL_CACHE_TTL_MS));
                assert_eq!(read.cache_scope, Some(CacheScope::Public));
                assert_eq!(read.contents.len(), 1);
                match &read.contents[0] {
                    ResourceContents::TextResourceContents {
                        text, mime_type, ..
                    } => {
                        assert_eq!(mime_type.as_deref(), Some(MARKDOWN_MIME_TYPE));
                        entry
                            .verify(text.as_bytes())
                            .expect("resource bytes must match manifest digest and size");
                    }
                    other => panic!("expected text resource contents, got {other:?}"),
                }
            }

            let dir_uri = format!("skill://{}", skill.name());
            let dir_res = registry
                .read_resource_directory(&dir_uri)
                .expect("skill directory must be readable");
            assert_eq!(dir_res.resources.len(), 1);
            assert_eq!(dir_res.resources[0].uri, skill.uri);
            assert_eq!(dir_res.resources[0].name, "SKILL.md");
        }
    }

    #[test]
    fn builtin_matches_filesystem_catalog_exactly() {
        let builtin = SkillRegistry::builtin();
        let disk_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let on_disk = SkillRegistry::from_dir(&disk_dir).expect("repo skills/ dir should load");

        assert_eq!(builtin.list_skills(), on_disk.list_skills());
        assert_eq!(builtin.resources(), on_disk.resources());

        for skill in &builtin.list_skills().skills {
            assert_eq!(
                builtin.get_skill(&skill.uri).unwrap(),
                on_disk.get_skill(&skill.uri).unwrap()
            );
            assert_eq!(
                builtin.read_resource(&skill.uri).unwrap(),
                on_disk.read_resource(&skill.uri).unwrap()
            );
            let dir_uri = format!("skill://{}", skill.name());
            assert_eq!(
                builtin.read_resource_directory(&dir_uri).unwrap(),
                on_disk.read_resource_directory(&dir_uri).unwrap()
            );
        }
    }

    #[test]
    fn filesystem_catalog_supports_nested_files_extra_frontmatter_and_blocks_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("custom-skill");
        let refs_dir = skill_dir.join("references");
        fs::create_dir_all(&refs_dir).unwrap();

        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: custom-skill\ndescription: Custom workflow\nlicense: MIT\nallowed-tools:\n  - Read\n---\n\n# Custom\n",
        )
        .unwrap();
        fs::write(refs_dir.join("guide.md"), "# Guide\nNested reference.\n").unwrap();
        // Minimal 1x1 PNG header bytes (non-UTF-8 binary asset)
        fs::write(
            skill_dir.join("icon.png"),
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff],
        )
        .unwrap();
        // Outside secret file that path traversal must never reach
        let outside_secret = tmp.path().join("secret.txt");
        fs::write(&outside_secret, "TOP_SECRET").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_secret, skill_dir.join("leak.md")).unwrap();
            let registry_with_symlink = SkillRegistry::from_dir(tmp.path()).unwrap();
            // SkillCatalog rejects the enclosing skill when it contains a symlink
            assert!(
                registry_with_symlink
                    .read_resource("skill://custom-skill/leak.md")
                    .is_none(),
                "symlinks inside skill directory must never be served"
            );
            fs::remove_file(skill_dir.join("leak.md")).unwrap();
        }

        let registry = SkillRegistry::from_dir(tmp.path()).unwrap();
        let listed = registry.list_skills();
        assert_eq!(listed.skills.len(), 1);
        let skill = &listed.skills[0];
        assert_eq!(
            skill.frontmatter.extra.get("license"),
            Some(&serde_json::json!("MIT"))
        );
        assert_eq!(
            skill.frontmatter.extra.get("allowed-tools"),
            Some(&serde_json::json!(["Read"]))
        );

        let nested = registry
            .read_resource("skill://custom-skill/references/guide.md")
            .expect("nested reference file must be served");
        assert!(matches!(
            &nested.contents[0],
            ResourceContents::TextResourceContents { text, mime_type, .. }
            if text.contains("Nested reference.") && mime_type.as_deref() == Some("text/markdown")
        ));

        let binary = registry
            .read_resource("skill://custom-skill/icon.png")
            .expect("binary asset must be served as blob");
        assert!(matches!(
            &binary.contents[0],
            ResourceContents::BlobResourceContents { mime_type, .. }
            if mime_type.as_deref() == Some("image/png")
        ));

        for traversal in [
            "skill://../secret.txt",
            "skill://custom-skill/../secret.txt",
            "skill://custom-skill/../../Cargo.toml",
            "skill://custom-skill//etc/passwd",
            "skill://custom-skill/%2e%2e/secret.txt",
        ] {
            assert!(
                registry.read_resource(traversal).is_none(),
                "path traversal URI '{traversal}' must not resolve"
            );
        }

        let err = registry.get_skill("skill://missing/SKILL.md").unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }
}
