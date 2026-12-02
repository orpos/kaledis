use std::{
    path::PathBuf,
    process::{Stdio, exit},
    sync::{Arc, RwLock},
    time::Duration,
};

use async_watcher::AsyncDebouncer;
use color_eyre::eyre::Context;
use colored::Colorize;
use console::Term;
use itertools::Itertools;
use tokio::{
    process::{Child, Command},
    signal,
    sync::broadcast::{Sender, channel},
};
use tracing::{info, warn};

use crate::{
    commands::build::{Builder, Strategy},
    dev_server::DevServer,
    home_manager::CURRENT_PLATFORM,
    utils::relative,
};

async fn spawn_file_reader(watching: Arc<RwLock<bool>>, local: &PathBuf, sender: Sender<Message>) {
    let local = local.clone();
    tokio::spawn(async move {
        let (mut c, mut r) = AsyncDebouncer::new_with_channel(
            Duration::from_millis(1),
            Some(Duration::from_millis(1)),
        )
        .await
        .unwrap();

        c.watcher()
            .watch(&local, async_watcher::notify::RecursiveMode::Recursive)
            .unwrap();
        while let Some(Ok(data)) = r.recv().await {
            {
                if !*watching.read().unwrap() {
                    continue;
                }
            }
            if data
                .iter()
                .filter(|x| !x.path.starts_with(local.join(".build")))
                .collect::<Vec<_>>()
                .len()
                < 1
            {
                continue;
            }
            sender
                .send(Message::BuildProject(Some(
                    data.iter()
                        .map(|x| x.path.clone())
                        .filter(|x| {
                            if let Some(ext) = x.extension()
                                && ext == "luau"
                            {
                                return true;
                            };
                            false
                        })
                        .unique()
                        .collect(),
                )))
                .unwrap();
        }
    });
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Message {
    CloseLove,
    BuildProject(Option<Vec<PathBuf>>),
    CloseDev,
}

async fn spawn_keyboard_handler(watching: Arc<RwLock<bool>>, sender: Sender<Message>) {
    tokio::task::spawn_blocking(move || {
        let term = Term::stdout();
        loop {
            let key = term.read_key().unwrap_or(console::Key::Unknown);
            match key {
                console::Key::Char('a') | console::Key::Char('A') => {
                    let mut auto_save = watching.write().unwrap();
                    if !*auto_save {
                        println!("   {} {}", "[+]".blue(), "Auto Save enabled");
                    } else {
                        println!("   {} {}", "[-]".blue(), "Auto Save disabled");
                    }
                    *auto_save = !*auto_save;
                }
                console::Key::Char('L') | console::Key::Char('l') => {
                    sender.send(Message::BuildProject(None)).unwrap();
                }
                console::Key::Char('Q') | console::Key::Char('q') => {
                    sender.send(Message::CloseDev).unwrap();
                    break;
                }
                console::Key::Escape => {
                    print!("[-] Closing...\r");
                    sender.send(Message::CloseLove).unwrap();
                }
                _ => {}
            }
        }
    });
}

pub async fn watch(base_path: Option<PathBuf>) {
    let local = relative(base_path.clone());
    println!("Watching...");
    println!("Press [L] if you want to build manually");
    println!("Press [A] if you want to toggle between auto build and manual mode.");
    println!("Press [Q] if you want to close the dev server.");
    println!("Press [Esc] if you want to close Love.");

    if !local.join("kaledis.toml").exists() {
        eprintln!("{}", "No project found!".red());
        return;
    }

    let builder = Builder::new(local.clone(), Strategy::BuildDev, false).await;

    let watching = Arc::new(RwLock::new(false));
    let (sender, mut receiver) = channel::<Message>(2);

    spawn_keyboard_handler(Arc::clone(&watching), sender.clone()).await;
    spawn_file_reader(watching, &local, sender.clone()).await;

    builder.clean_build_folder().await.unwrap();
    builder.add_assets(None, false).await;
    let modules = builder.transpile().await;
    builder.handle_conf_file(modules).await;
    
    let mut path = builder
        .home
        .get_path(&builder.config.love, CURRENT_PLATFORM.clone())
        .await;

    // lovec supports logs
    #[cfg(windows)]
    path.push("lovec.exe");

    #[cfg(target_os = "linux")]
    path.push("love2d.AppImage");

    // The macOS download is an app bundle; spawn the executable inside it.
    #[cfg(target_os = "macos")]
    {
        path.push("love.app/Contents/MacOS/love");
        // Zip extraction drops the executable bit, so restore it.
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o755);
            let _ = std::fs::set_permissions(&path, perms);
        }
    }

    let sppawn = async || {
        #[cfg(target_os = "linux")]
        if let Ok(mut chd) = Command::new("chmod")
            .current_dir(&path.parent().unwrap())
            .args(["+x", &path.to_string_lossy()])
            .spawn()
            .context("Spawning the process")
        {
            chd.wait().await.unwrap();
        }
        Command::new(&path)
            .current_dir(&path.parent().unwrap())
            .arg(&builder.paths.build)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("Spawning the process")
            .unwrap()
    };
    let mut child: Option<Child> = Some(sppawn().await);

    let mut server: Option<DevServer> = None;

    tokio::spawn(async move {
        signal::ctrl_c()
            .await
            .expect("failed to listen to control+c");
        println!("\n\n{} Ctrl+C detected. Closing...\n\n", "[!]".red());
        sender.send(Message::CloseDev).unwrap();
    });

    while let Ok(message) = receiver.recv().await {
        if !builder.config.hmr {
            if let Some(mut child) = child.take() {
                if let Err(err) = child.kill().await {
                    tracing::debug!("{}\n{}", err, "Failed to kill love2d process.".red());
                    tracing::warn!("Failed to kill love2d process.");
                } else if let Message::CloseLove = message {
                    info!("Closed love");
                };
            }
        }
        if let Message::CloseDev = message {
            exit(0);
        }
        if let Message::BuildProject(change) = message {
            if builder.config.hmr
            && let Some(files) = &change
            {
                builder.add_assets(None, false).await;
                for file in files {
                    builder._transpile_files(&file, &builder.paths.build).await;
                }
            } else {
                builder.clean_build_folder().await.unwrap();
                let modules = builder.transpile().await;
                builder.add_assets(None, false).await;
                builder.handle_conf_file(modules).await;
            }
            info!("Built");

            if let None = child {
                child = Some(sppawn().await);
            // The child died
            } else if let Some(chd) = &mut child
                && let Ok(Some(_)) = chd.try_wait()
            {
                warn!("Love died, respawning...");
                child = Some(sppawn().await);
                if let Some(server) = server.take() {
                    server.close();
                };
            } else if let Some(files) = &change {
                if server.is_none() {
                    server = Some(
                        DevServer::new("127.0.0.1:9532".to_owned())
                            .await
                            .expect("Failed to start dev server"),
                    );
                }
                if let Some(server) = &mut server {
                    server
                        .dispatch(
                            "update",
                            files
                                .iter()
                                .map(|x| {
                                    x.strip_prefix(&builder.paths.src)
                                        .expect("Invalid prefix path, report this error on github.")
                                        .with_extension("lua")
                                        .to_string_lossy()
                                        .to_string()
                                })
                                .join(",")
                                .as_bytes()
                                .to_vec(),
                        )
                        .await
                        .expect("Failed to dispatch update");
                }
            } else {
                if server.is_none() {
                    server = Some(
                        DevServer::new("127.0.0.1:9532".to_owned())
                            .await
                            .expect("Failed to start dev server"),
                    );
                }
                if let Some(server) = &mut server {
                    if let Err(error) = server.dispatch("update", b"main.lua".to_vec()).await {
                        warn!("Failed to dispatch update... {:?}", error);
                    };
                }
            }
        }
    }
}
