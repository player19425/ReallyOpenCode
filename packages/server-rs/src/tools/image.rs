//! `generate_image`: generate or edit images through the configured image model API.
//!
//! Mirrors OpenCode's `generate_image` tool for third-party providers: OpenAI-compatible
//! `/images/generations` hosts work by setting `provider.<id>.options.baseURL` and declaring a
//! model with `"type": "image"` (or an image-capable model id). The tool runs fully async and
//! saves generated images to the session directory (or an explicit `path`).

use std::path::{Path, PathBuf};

use opencode_ai::{ImageRequest, ImageResponse, MediaAsset, Model};
use serde_json::{Value, json};

use crate::providers::Providers;
use crate::session::SessionService;
use crate::tools::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};
use crate::util::new_id;

const MAX_INPUT_BYTES: usize = 20 * 1024 * 1024;
const MAX_INPUT_IMAGES: usize = 16;

pub struct GenerateImageTool {
    sessions: SessionService,
    providers: Providers,
}

impl GenerateImageTool {
    pub fn new(sessions: SessionService, providers: Providers) -> Self {
        Self {
            sessions,
            providers,
        }
    }

    async fn execute_inner(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let prompt = required_string(&input, "prompt")?;
        let model_setting = optional_string(&input, "model");
        let (provider_id, model_id, variant) = match model_setting.as_deref() {
            Some(reference) => parse_model_input(reference)?,
            None => {
                let preferred = self
                    .sessions
                    .get(&ctx.session_id)
                    .ok()
                    .and_then(|session| {
                        session
                            .pointer("/model/providerID")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                let (provider_id, model_id) = self
                    .providers
                    .default_image_model(preferred.as_deref())
                    .ok_or_else(|| {
                        ToolError::new(
                            "No image model is available. Configure an image provider/API (for example an OpenAI-compatible provider with options.baseURL and a model with type: \"image\") or set experimental.image_generate.model.",
                        )
                    })?;
                (provider_id, model_id, None)
            }
        };
        let model = self
            .providers
            .resolve_image_model(&provider_id, &model_id)
            .map_err(ToolError::new)?;
        let model_ref = format!(
            "{provider_id}/{model_id}{}",
            variant.as_deref().map(|value| format!("#{value}")).unwrap_or_default()
        );

        let sources: Vec<String> = input
            .get("images")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if sources.len() > MAX_INPUT_IMAGES {
            return Err(ToolError::new(format!(
                "At most {MAX_INPUT_IMAGES} input images are supported."
            )));
        }
        let mut images = Vec::with_capacity(sources.len());
        for source in &sources {
            images.push(load_image(&self.providers, source, &ctx.directory).await?);
        }

        let aspect = optional_string(&input, "aspect");
        let resolution = optional_string(&input, "resolution");
        let response = generate_request(
            &self.providers,
            model,
            prompt,
            images,
            Some(1),
            aspect,
            resolution,
        )
        .await
        .map_err(ToolError::new)?;
        if response.images.is_empty() {
            return Err(ToolError::new(format!("{model_ref} returned no image.")));
        }

        let target = optional_string(&input, "path").map(|path| resolve_output_path(&ctx.directory, &path));
        let stem = target.clone().unwrap_or_else(|| {
            ctx.directory
                .join("generated-images")
                .join(format!("image_{}", new_id("img")))
        });
        let saved = save_images(&self.providers, response.images, &stem).await?;
        let files: Vec<String> = saved.iter().map(|path| path.to_string_lossy().into_owned()).collect();
        let message = if files.len() == 1 {
            format!(
                "Image request finished. Saved image: {} ({model_ref}).\nUse the read tool on this path to view the image.",
                files[0]
            )
        } else {
            format!(
                "Image request finished. Saved {} images: {} ({model_ref}).\nUse the read tool on these paths to view the images.",
                files.len(),
                files.join(", ")
            )
        };
        Ok(ToolOutput::text(message).with_metadata(json!({
            "model": model_ref,
            "path": files.first(),
            "paths": files,
            "images": files.len(),
        })))
    }
}

impl Tool for GenerateImageTool {
    fn name(&self) -> &str {
        "generate_image"
    }

    fn description(&self) -> &str {
        "Generates a new image, or edits existing ones, with the configured image model API. Use for creating or editing images; images passed in `images` are edit sources or style/subject references. Saves the result to a file and returns its path."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "What to create, or for edits what to change. Be specific about subject, style, composition and text."
                },
                "images": {
                    "type": "array",
                    "items": { "type": "string" },
                    "maxItems": 16,
                    "description": "Optional input images to edit or use as references: local file paths relative to the session directory (or absolute) or http(s) URLs."
                },
                "aspect": {
                    "type": "string",
                    "description": "Optional output aspect ratio as width:height, such as 16:9 or 1:1."
                },
                "resolution": {
                    "type": "string",
                    "description": "Optional output size tier, such as 1K, 2K or 4K."
                },
                "model": {
                    "type": "string",
                    "description": "Optional image model as providerID/modelID (or providerID/modelID#variant). Omit to use the configured default."
                },
                "path": {
                    "type": "string",
                    "description": "Optional output path relative to the session directory (or absolute). Extension is replaced with the image's real format; extra images get -1, -2, … suffixes."
                }
            },
            "required": ["prompt"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            if !input.is_object() {
                return Err(ToolError::new(
                    "Invalid generate_image input: expected an object",
                ));
            }
            self.execute_inner(input, ctx).await
        })
    }
}

/// Shared image request execution used by the tool and the HTTP generate endpoint.
pub async fn generate_request(
    providers: &Providers,
    model: Model,
    prompt: String,
    images: Vec<MediaAsset>,
    n: Option<u32>,
    aspect: Option<String>,
    resolution: Option<String>,
) -> Result<ImageResponse, String> {
    let mut request = ImageRequest::new(model, prompt);
    if let Some(n) = n {
        request = request
            .try_n(n)
            .map_err(|error| error.to_string())?;
    }
    if let Some(aspect) = aspect.filter(|value| !value.trim().is_empty()) {
        request = request.aspect(aspect);
    }
    if let Some(resolution) = resolution.filter(|value| !value.trim().is_empty()) {
        request = request.resolution(resolution);
    }
    if !images.is_empty() {
        request = request.images(images);
    }
    providers
        .client()
        .image()
        .generate(request)
        .await
        .map_err(|error| error.to_string())
}

pub fn parse_model_input(reference: &str) -> Result<(String, String, Option<String>), ToolError> {
    let (base, variant) = match reference.split_once('#') {
        Some((base, variant)) if !variant.is_empty() => (base, Some(variant.to_string())),
        _ => (reference, None),
    };
    let Some((provider, model)) = base.split_once('/') else {
        return Err(ToolError::new(format!(
            "Invalid image model \"{reference}\". Use providerID/modelID or providerID/modelID#variant."
        )));
    };
    if provider.trim().is_empty() || model.trim().is_empty() {
        return Err(ToolError::new(format!(
            "Invalid image model \"{reference}\". Use providerID/modelID or providerID/modelID#variant."
        )));
    }
    Ok((provider.trim().to_string(), model.trim().to_string(), variant))
}

async fn load_image(
    providers: &Providers,
    source: &str,
    directory: &Path,
) -> Result<MediaAsset, ToolError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(ToolError::new("Image path or URL must not be empty"));
    }
    if source.starts_with("http://") || source.starts_with("https://") {
        let asset = MediaAsset::from_url(source);
        let bytes = asset
            .bytes(providers.client())
            .await
            .map_err(|error| ToolError::new(format!("Unable to download {source}: {error}")))?;
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(ToolError::new(format!("{source} is larger than 20 MiB.")));
        }
        let mime = detect_image_mime(&bytes)
            .or_else(|| mime_from_name(source))
            .ok_or_else(|| ToolError::new(format!("{source} is not a PNG, JPEG, WebP or GIF image.")))?;
        return Ok(MediaAsset::from_bytes(bytes, mime));
    }
    let raw = Path::new(source);
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        directory.join(raw)
    };
    let bytes = tokio::fs::read(&path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ToolError::new(format!("File not found: {source}"))
        } else {
            ToolError::new(format!("Unable to read {source}: {error}"))
        }
    })?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(ToolError::new(format!("{source} is larger than 20 MiB.")));
    }
    let mime = detect_image_mime(&bytes)
        .or_else(|| mime_from_name(source))
        .ok_or_else(|| ToolError::new(format!("{source} is not a PNG, JPEG, WebP or GIF image.")))?;
    Ok(MediaAsset::from_bytes(bytes, mime))
}

async fn save_images(
    providers: &Providers,
    images: Vec<MediaAsset>,
    stem: &Path,
) -> Result<Vec<PathBuf>, ToolError> {
    let client = providers.client();
    let mut saved = Vec::with_capacity(images.len());
    for (index, asset) in images.into_iter().enumerate() {
        let bytes = asset
            .bytes(client)
            .await
            .map_err(|error| ToolError::new(format!("Unable to read generated image: {error}")))?;
        let mime = detect_image_mime(&bytes).unwrap_or_else(|| asset.media_type.clone());
        let path = numbered_path(stem, &mime, index);
        if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                ToolError::new(format!("Unable to create {}: {error}", parent.display()))
            })?;
        }
        tokio::fs::write(&path, &bytes)
            .await
            .map_err(|error| ToolError::new(format!("Unable to write {}: {error}", path.display())))?;
        saved.push(path);
    }
    Ok(saved)
}

fn numbered_path(stem: &Path, mime: &str, index: usize) -> PathBuf {
    let extension = extension_for_mime(mime);
    let base = stem.with_extension("");
    let base_text = base.to_string_lossy();
    if index == 0 {
        PathBuf::from(format!("{base_text}.{extension}"))
    } else {
        PathBuf::from(format!("{base_text}-{}.{extension}", index - 1))
    }
}

fn resolve_output_path(directory: &Path, path: &str) -> PathBuf {
    let raw = Path::new(path);
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        directory.join(raw)
    }
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "png",
    }
}

pub fn detect_image_mime(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png".to_string());
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg".to_string());
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif".to_string());
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".to_string());
    }
    None
}

fn mime_from_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next()?;
    match ext {
        "png" => Some("image/png".to_string()),
        "jpg" | "jpeg" => Some("image/jpeg".to_string()),
        "webp" => Some("image/webp".to_string()),
        "gif" => Some("image/gif".to_string()),
        _ => None,
    }
}

fn required_string(input: &Value, key: &str) -> Result<String, ToolError> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ToolError::new(format!("Invalid generate_image input: {key} must not be empty")))
}

fn optional_string(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_references_and_accepts_openai_compatible() {
        assert_eq!(
            parse_model_input("acme/gpt-image-1#hd").unwrap(),
            ("acme".to_string(), "gpt-image-1".to_string(), Some("hd".to_string()))
        );
        assert!(parse_model_input("no-slash").is_err());
    }

    #[test]
    fn detects_image_formats_and_extensions() {
        assert_eq!(detect_image_mime(b"\x89PNG\r\n\x1a\nrest").as_deref(), Some("image/png"));
        assert_eq!(detect_image_mime(&[0xff, 0xd8, 0xff, 0x00]).as_deref(), Some("image/jpeg"));
        assert_eq!(extension_for_mime("image/jpeg"), "jpg");
        assert_eq!(
            numbered_path(Path::new("out/image.png"), "image/jpeg", 1),
            PathBuf::from("out/image-0.jpg")
        );
    }
}
