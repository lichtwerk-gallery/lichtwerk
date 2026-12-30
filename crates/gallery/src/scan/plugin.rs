mod library;

use crate::media::MediaKind;
use anyhow::{Context, Result, ensure};
use library::Library;
use mlua::{ChunkMode, Function, HookTriggers, Lua, LuaOptions, StdLib, Table, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use tokio::{fs::File, io::AsyncReadExt};

const SCRIPT_LIMIT: u64 = 256 * 1024;
const MAX_TAGS: usize = 32;

const CONFIG_LIMIT: u64 = 64 * 1024;
const MAX_PLUGINS: usize = 16;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginConfig {
    plugins: Vec<PathBuf>,
}

pub(super) struct TagScripts {
    scripts: Vec<(PathBuf, TagScript)>,
    pub revision: Vec<u8>,
}

struct TagScript {
    lua: Lua,
    hook: Function,
    library: Library,
}

#[derive(serde::Serialize)]
pub(super) struct Tag {
    pub namespace: String,
    pub name: String,
    pub key: String,
    pub image: Option<String>,
    pub description: Option<String>,
    pub plugin_priority: i32,
}

impl TagScripts {
    pub(super) async fn load(
        config: Option<&Path>,
        legacy: Option<&Path>,
        root: &Path,
    ) -> Result<Self> {
        let paths = match config {
            Some(path) => config_paths(path).await?,
            None => legacy.into_iter().map(Path::to_owned).collect(),
        };
        let mut scripts = Vec::with_capacity(paths.len());
        let mut digest = Sha256::new();
        for path in paths {
            let source = read_script(&path).await?;
            digest.update((source.len() as u64).to_le_bytes());
            digest.update(&source);
            let library = Library::open(root)
                .await
                .context("Could not open the media library for Lua")?;
            let script = TagScript::compile(&source, library)
                .await
                .with_context(|| format!("Could not initialize scan plugin {}", path.display()))?;
            scripts.push((path, script));
        }
        Ok(Self {
            scripts,
            revision: digest.finalize().to_vec(),
        })
    }

    pub(super) fn active(&self) -> bool {
        !self.scripts.is_empty()
    }

    pub(super) async fn cover_image(&self, path: String) -> Result<Vec<u8>> {
        let (_, script) = self.scripts.first().context("No active Lua scan plugins")?;
        script.cover_image(path).await
    }

    pub(super) async fn tags(&self, path: &str, name: &str, kind: MediaKind) -> Result<Vec<Tag>> {
        let mut tags = Vec::new();
        for (index, (file, script)) in self.scripts.iter().enumerate() {
            let mut additional = script
                .tags(path, name, kind, &tags)
                .await
                .with_context(|| format!("Scan plugin {}", file.display()))?;
            for tag in &mut additional {
                tag.plugin_priority = index as i32;
            }
            tags.extend(additional);
        }
        Ok(tags)
    }
}

async fn config_paths(path: &Path) -> Result<Vec<PathBuf>> {
    ensure!(
        path.is_absolute(),
        "GALLERY_SCAN_PLUGINS_CONFIG must be an absolute path"
    );
    let dir = path
        .parent()
        .context("Scan plugin configuration has no parent directory")?;
    let mut bytes = Vec::new();
    File::open(path)
        .await
        .with_context(|| {
            format!(
                "Could not open scan plugin configuration {}",
                path.display()
            )
        })?
        .take(CONFIG_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() as u64 <= CONFIG_LIMIT,
        "Scan plugin configuration exceeds 64 KiB"
    );
    let config: PluginConfig =
        serde_json::from_slice(&bytes).context("Invalid scan plugin configuration JSON")?;
    ensure!(
        config.plugins.len() <= MAX_PLUGINS,
        "Configure at most 16 scan plugins"
    );
    config
        .plugins
        .into_iter()
        .map(|file| {
            ensure!(
                !file.as_os_str().is_empty(),
                "Scan plugin paths must not be empty"
            );
            Ok(dir.join(file))
        })
        .collect()
}

async fn read_script(path: &Path) -> Result<Vec<u8>> {
    ensure!(
        path.is_absolute(),
        "GALLERY_TAG_SCRIPT must be an absolute path"
    );
    let mut source = Vec::new();
    File::open(path)
        .await
        .with_context(|| format!("Could not open Lua tag script {}", path.display()))?
        .take(SCRIPT_LIMIT + 1)
        .read_to_end(&mut source)
        .await?;
    ensure!(
        source.len() as u64 <= SCRIPT_LIMIT,
        "Lua tag script exceeds 256 KiB"
    );
    Ok(source)
}

impl TagScript {
    async fn compile(source: &[u8], library: Library) -> Result<Self> {
        let lua = Lua::new_with(
            StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8,
            LuaOptions::default(),
        )?;
        lua.set_memory_limit(8 * 1024 * 1024)?;
        for name in [
            "dofile",
            "loadfile",
            "load",
            "pcall",
            "xpcall",
            "collectgarbage",
            "print",
            "warn",
        ] {
            lua.globals().set(name, Value::Nil)?;
        }
        library.register(&lua)?;
        Self::limit_instructions(&lua)?;
        let exports: Table = lua
            .load(source)
            .set_name("gallery-tag-script")
            .set_mode(ChunkMode::Text)
            .eval_async()
            .await
            .context("Could not load Lua tag script")?;
        ensure!(
            matches!(exports.raw_get::<Value>("api_version")?, Value::Integer(1)),
            "Unsupported Lua tag API version"
        );
        let hook = exports
            .raw_get::<Function>("tags_for_media")
            .context("Lua tag script must export tags_for_media")?;
        Ok(Self { lua, hook, library })
    }

    pub(super) async fn cover_image(&self, path: String) -> Result<Vec<u8>> {
        let bytes = self.library.cover_bytes(path).await?;
        ensure!(
            crate::tag_media::valid_cover_jpeg(&bytes),
            "A cover outside the catalog must be a JPEG up to 1 MiB"
        );
        Ok(bytes)
    }

    fn limit_instructions(lua: &Lua) -> mlua::Result<()> {
        lua.set_global_hook(
            HookTriggers::new().every_nth_instruction(100_000),
            |_, _| {
                Err(mlua::Error::RuntimeError(
                    "Lua tag script exceeded its instruction limit".into(),
                ))
            },
        )
    }

    /// Builds the Lua media table, carrying earlier plugins' tags deduplicated
    /// by namespace and key.
    fn media_input(
        &self,
        path: &str,
        name: &str,
        kind: MediaKind,
        previous: &[Tag],
    ) -> mlua::Result<Table> {
        let media = self.lua.create_table()?;
        media.set("path", path)?;
        media.set("name", name)?;
        media.set("kind", kind.as_str())?;
        let mut seen = HashSet::new();
        media.set(
            "tags",
            self.lua.create_sequence_from(
                previous
                    .iter()
                    .filter(|tag| seen.insert((tag.namespace.as_str(), tag.key.as_str())))
                    .map(|tag| {
                        if tag.namespace.is_empty() {
                            tag.name.clone()
                        } else {
                            format!("{}::{}", tag.namespace, tag.name)
                        }
                    }),
            )?,
        )?;
        Ok(media)
    }

    /// Runs the script's tag hook with the call budget reset and instruction
    /// limit installed.
    async fn evaluate_hook(&self, media: Table) -> Result<Table> {
        self.library.reset_budget();
        Self::limit_instructions(&self.lua)?;
        self.hook
            .call_async::<Table>(media)
            .await
            .context("Lua tags_for_media failed")
    }

    /// Validates the hook result and converts it into tags.
    fn parse_tags(values: &Table) -> Result<Vec<Tag>> {
        let length = values.raw_len();
        ensure!(
            length <= MAX_TAGS,
            "Lua tag script returned more than 32 tags"
        );
        let mut tags = Vec::with_capacity(length);
        for entry in values.pairs::<Value, Value>() {
            let (index, value) = entry?;
            ensure!(
                matches!(index, Value::Integer(i) if i > 0 && i <= length as i64),
                "Lua tags must be a dense array"
            );
            tags.push(parse_tag(value)?);
        }
        ensure!(tags.len() == length, "Lua tags must be a dense array");
        Ok(tags)
    }

    async fn tags(
        &self,
        path: &str,
        name: &str,
        kind: MediaKind,
        previous: &[Tag],
    ) -> Result<Vec<Tag>> {
        let media = self.media_input(path, name, kind, previous)?;
        let values = self.evaluate_hook(media).await?;
        Self::parse_tags(&values)
    }
}

fn parse_tag(value: Value) -> Result<Tag> {
    let (value, image, description) = match value {
        Value::String(value) => (value, None, None),
        Value::Table(spec) => {
            let name = spec
                .raw_get::<mlua::String>("name")
                .context("Lua tag descriptor requires a name")?;
            let image = spec
                .raw_get::<Option<String>>("image")
                .context("Lua tag image must be a relative path")?;
            if let Some(path) = &image {
                library::validate_file_path(path)?;
            }
            let description = match spec.raw_get::<Value>("description")? {
                Value::Nil => None,
                Value::String(text) => {
                    let text = text.to_str().context("Lua tag description must be UTF-8")?;
                    let text = crate::catalog::normalize_description(text.as_ref())
                        .context("Lua tag description may contain up to 4,000 characters and cannot contain null bytes")?;
                    Some(text.to_owned())
                }
                _ => anyhow::bail!("Lua tag description must be a string"),
            };
            (name, image, description)
        }
        _ => anyhow::bail!("Lua tags must be strings or descriptors"),
    };
    let value = value.to_str()?;
    let (namespace, name) = crate::catalog::tag_parts(value.as_ref())
        .context("Lua script returned an invalid tag name")?;
    Ok(Tag {
        namespace,
        name: name.into(),
        key: format!("name:{}", name.to_lowercase()),
        image,
        description,
        plugin_priority: 0,
    })
}
