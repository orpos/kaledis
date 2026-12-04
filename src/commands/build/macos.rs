use color_eyre::{
    Section,
    eyre::{Context, ContextCompat},
};
use colored::Colorize;
use fs_err::tokio::{File, create_dir_all, hard_link};
use icns::{IconFamily, IconType, PixelFormat};
use image::{DynamicImage, ImageReader, imageops::FilterType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::warn;

use crate::{commands::build::Builder, toml_conf::KaledisConfig};

fn resize_to_icns(img: &DynamicImage, size: u32) -> icns::Image {
    let resized = img
        .resize_exact(size, size, FilterType::Lanczos3)
        .to_rgba8();

    icns::Image::from_data(PixelFormat::RGBA, size, size, resized.into_raw())
        .expect("failed to convert image")
}

pub async fn build_macos(builder: &Builder, data: &[u8]) -> color_eyre::Result<()> {
    if builder.config.mac.is_none() {
        warn!("No valid macos config, skipping macos build");
        return Ok(());
    }

    let signing = if cfg!(target_os = "macos") {
        "macOS builds are ad-hoc signed, not notarized, so Gatekeeper will warn users who download them."
    } else {
        "macOS builds are unsigned when built on this platform. Build on macOS to get an ad-hoc signed app."
    };
    println!(
        "{}",
        format!(
            "WARNING: {signing} If you want to publish it officially i recommend using https://github.com/love2d/love/actions/"
        )
        .yellow()
    );

    let dists = builder.paths.dist.join("Macos");
    let contents = dists.join("love.app").join("Contents");
    let resources = contents.join("Resources");

    if let Some(icon) = &builder.config.icon {
        let img = ImageReader::open(builder.paths.root.join(icon))?.decode()?;
        let mut family = IconFamily::new();

        // Every size an .iconset produces, up to 1024x1024 (512@2x)
        for (size, icon_type) in [
            (16, IconType::RGBA32_16x16),
            (32, IconType::RGBA32_16x16_2x),
            (32, IconType::RGBA32_32x32),
            (64, IconType::RGBA32_32x32_2x),
            (128, IconType::RGBA32_128x128),
            (256, IconType::RGBA32_128x128_2x),
            (256, IconType::RGBA32_256x256),
            (512, IconType::RGBA32_256x256_2x),
            (512, IconType::RGBA32_512x512),
            (1024, IconType::RGBA32_512x512_2x),
        ] {
            family.add_icon_with_type(&resize_to_icns(&img, size), icon_type)?;
        }

        // Replace LÖVE's own icon file, which Info.plist's CFBundleIconFile points at.
        // (rewrite_app_files removes CFBundleIconName so the asset catalog
        // icon in Assets.car doesn't take precedence.)
        let file = std::io::BufWriter::new(
            std::fs::File::create(resources.join("OS X AppIcon.icns"))
                .context("Writing the app icon")?,
        );
        family.write(file).context("Writing the app icon")?;
    }

    create_dir_all(&dists)
        .await
        .expect("Failed to create macos dist folder");

    macro_rules! create {
        ($name: expr, $value :expr) => {{
            let mut f = File::create($name).await.expect("Failed to create file");
            f.write_all(&$value).await.expect("Failed to write files");
        }};
    }

    for pattern in &builder.config.layout.external {
        for path in glob::glob(&builder.paths.root.join(pattern).to_string_lossy())
            .context("Building for macos")?
            .filter_map(Result::ok)
        {
            let output_path = resources.join(
                path.strip_prefix(&builder.paths.root)
                    .context("Building for macos")
                    .suggestion("Don't use assets outside the root of your project")
                    .expect("Failed to strip root"),
            );
            create_dir_all(output_path.parent().unwrap()).await?;
            hard_link(&path, output_path).await?;
        }
    }

    create!(
        resources.join(format!("{}.love", &builder.config.project_name)),
        data
    );

    let plist_path = contents.join("Info.plist");
    let data = {
        let mut plist_file = File::open(&plist_path).await?;
        rewrite_app_files(&builder.config, &mut plist_file).await?
    };

    create!(plist_path, data.as_bytes());

    // Adding the .love file, icon and Info.plist changes invalidates LÖVE's
    // signature. Re-sign ad-hoc so the bundle is valid again (still not notarized).
    #[cfg(target_os = "macos")]
    {
        let app = dists.join("love.app");
        match tokio::process::Command::new("codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(&app)
            .output()
            .await
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => warn!(
                "Ad-hoc signing failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => warn!("Could not run codesign: {e}"),
        }
    }

    Ok(())
}

// Credit: https://github.com/camchenry/boon

/// Rewrites the macOS application files to contain the project's info
async fn rewrite_app_files(config: &KaledisConfig, file: &mut File) -> color_eyre::Result<String> {
    let mac = config
        .mac
        .as_ref()
        .wrap_err("No Mac manifest in kaledis.toml")
        .suggestion("Try adding the mac field on the manifest")?;
    let mut buffer = String::new();
    file.read_to_string(&mut buffer).await?;
    let re = regex::Regex::new("(CFBundleIdentifier.*\n\t<string>)(.*)(</string>)")
        .context("Failed to create regex")?;

    buffer = re
        .replace(buffer.as_str(), |caps: &regex::Captures| {
            [
                caps.get(1).expect("Could not get capture").as_str(),
                mac.id.as_str(),
                caps.get(3).expect("Could not get capture").as_str(),
            ]
            .join("")
        })
        .to_string();
    let re = regex::Regex::new("(CFBundleName.*\n\t<string>)(.*)(</string>)")
        .context("Could not create regex")?;
    buffer = re
        .replace(buffer.as_str(), |caps: &regex::Captures| {
            [
                caps.get(1).expect("Could not get capture").as_str(),
                config.project_name.as_str(),
                caps.get(3).expect("Could not get capture").as_str(),
            ]
            .join("")
        })
        .to_string();
    let re = regex::RegexBuilder::new("^\t<key>UTExportedTypeDeclarations.*(\n.*)+\t</array>\n")
        .multi_line(true)
        .build()
        .context("Could not build regex")?;
    buffer = re.replace(buffer.as_str(), "").to_string();

    if config.icon.is_some() {
        // Otherwise macOS prefers LÖVE's icon from the Assets.car asset catalog
        // over the .icns file we wrote.
        let re = regex::Regex::new("\t<key>CFBundleIconName</key>\n\t<string>.*</string>\n")
            .context("Could not create regex")?;
        buffer = re.replace(buffer.as_str(), "").to_string();
    }
    Ok(buffer)
}
