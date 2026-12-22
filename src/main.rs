//! Signal Messenger client for terminal

use std::path::PathBuf;
use std::time::Duration;

use std::fs;
use std::io::Write as _;

use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use clap::Parser;
use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event as CEvent, EventStream, KeyEvent,
        KeyEventKind, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use gurk::signal::LocalPool;
use gurk::{app::App, config::Config};
use gurk::{backoff::Backoff, passphrase::Passphrase};
use gurk::{
    onboarding,
    storage::{SqliteStorage, Storage, sync_from_signal},
};
use gurk::{signal, ui};
use presage::libsignal_service::content::Content;
use presage::model::messages::Received;
use ratatui::{
    Terminal,
    backend::{Backend, ClearType, CrosstermBackend},
};
use tokio::{runtime, select, sync::mpsc, time::Instant};
use tokio_stream::{Stream, StreamExt};
use tracing::{debug, error, info, warn};
use url::Url;

const TARGET_FPS: u64 = 144;
const RECEIPT_TICK_PERIOD: u64 = 144;
const FRAME_BUDGET: Duration = Duration::from_millis(1000 / TARGET_FPS);
const SAVE_BUDGET: Duration = Duration::from_millis(1000);
const RECEIPT_BUDGET: Duration = Duration::from_millis(RECEIPT_TICK_PERIOD * 1000 / TARGET_FPS);

#[derive(Debug, Parser)]
#[command(author, version = concat!(env!("CARGO_PKG_VERSION"), " (signal-fork)"), about, long_about = None)]
struct Args {
    /// Enables logging to `gurk.log` in the current working directory according to RUST_LOG
    #[arg(short, long = "verbose")]
    verbosity: bool,
    /// Relinks the device (helpful when device was unlinked)
    #[arg(long)]
    relink: bool,
    /// Passphrase to use for encrypting the database
    ///
    /// When omitted, passphrase is read from the config file, passphrase_command, and if missing, prompted for.
    #[arg(long, short, conflicts_with = "passphrase_command")]
    passphrase: Option<Passphrase>,
    /// Get a passphrase from external command. For example `pass`(password-store)
    ///
    /// When omitted, passphrase_command is read from the env "GURK_PASSPHRASE_COMMAND".
    #[arg(long, conflicts_with = "passphrase")]
    passphrase_command: Option<String>,
    /// Path to config file (overrides default config search paths)
    ///
    /// Can also be set via GURK_CONFIG environment variable.
    #[arg(long, short, env = "GURK_CONFIG")]
    config: Option<PathBuf>,
    /// Path to data directory (overrides config file's data_dir)
    ///
    /// Can also be set via GURK_DATA_DIR environment variable.
    #[arg(long, env = "GURK_DATA_DIR")]
    data_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let mut args = Args::parse();

    let _guard = if args.verbosity {
        let file_appender = tracing_appender::rolling::never("./", "gurk.log");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        tracing_subscriber::fmt::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(non_blocking)
            .with_ansi(false)
            .init();
        Some(guard)
    } else {
        None
    };

    log_panics::init();

    let config_path = args.config.take().or_else(gurk::config::installed_config);
    let (mut config, passphrase) = match config_path
        .as_deref()
        .map(|p| {
            Config::load(p).with_context(|| format!("failed to load config from {}", p.display()))
        })
        .transpose()?
    {
        Some(config) => {
            let mut config = config.report_deprecated_keys();
            let passphrase = Passphrase::get(
                args.passphrase.take(),
                args.passphrase_command.take(),
                &mut config,
            )?;
            (config, passphrase)
        }
        None => onboarding::run()?,
    };

    // CLI --data-dir overrides config file and clears any hardcoded paths
    if let Some(data_dir) = args.data_dir.take() {
        config.data_dir = data_dir;
        // Clear sqlite config so db path is derived from data_dir
        config.sqlite = None;
    }

    let runtime = runtime::Builder::new_multi_thread()
        .thread_stack_size(8 * 1024 * 1024)
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(run(
        config,
        passphrase,
        args.relink,
        config_path.or_else(gurk::config::installed_config),
    ))
}

async fn is_online() -> bool {
    tokio::net::TcpStream::connect("detectportal.firefox.com:80")
        .await
        .is_ok()
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Event {
    CatchingUp(bool),
    Click(MouseEvent),
    Input(KeyEvent),
    Paste(String),
    Message(Box<Content>),
    Resize { cols: u16, rows: u16 },
    Quit(Option<anyhow::Error>),
    ContactSynced(DateTime<Utc>),
    Tick,
    AppEvent(gurk::event::Event),
}

impl Event {
    fn requests_redraw(&self, catching_up: bool) -> bool {
        !catching_up
            || matches!(
                self,
                Self::CatchingUp(_)
                    | Self::Input(_)
                    | Self::Paste(_)
                    | Self::Click(_)
                    | Self::Resize { .. }
            )
    }
}

// Send queue boundaries through the same FIFO as the messages so the UI resumes only
// after it has applied every queued message, not just when Signal has downloaded them.
async fn forward_messages(
    mut messages: impl Stream<Item = Received> + Unpin,
    tx: &mpsc::Sender<Event>,
    backoff: &mut Backoff,
) -> Result<(), mpsc::error::SendError<Event>> {
    tx.send(Event::CatchingUp(true)).await?;
    let mut catching_up = true;
    while let Some(received) = messages.next().await {
        let event = match received {
            Received::Content(content) => Event::Message(content),
            Received::QueueEmpty => {
                catching_up = false;
                Event::CatchingUp(false)
            }
            Received::Contacts { .. } => {
                // TODO: <https://github.com/boxdot/gurk-rs/issues/349>
                warn!("Received contacts, but not implemented yet");
                continue;
            }
            Received::DecryptionError(service_id) => {
                error!(?service_id, "Received decryption error");
                continue;
            }
        };
        backoff.reset();
        tx.send(event).await?;
    }
    // A disconnect can interrupt catch-up before the queue-empty marker arrives.
    if catching_up {
        tx.send(Event::CatchingUp(false)).await?;
    }
    Ok(())
}

async fn run(
    config: Config,
    passphrase: Passphrase,
    relink: bool,
    config_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    fs::create_dir_all(&config.data_dir).context("could not create data dir")?;
    let local_pool = LocalPool::new();

    let mut signal_manager =
        signal::ensure_linked_device(relink, local_pool.clone(), &config, &passphrase).await?;

    let mut storage: Box<dyn Storage> = {
        let url = match config
            .sqlite
            .as_ref()
            .map(|sqlite_config| sqlite_config.url.clone())
        {
            Some(url) => url,
            None => Url::from_file_path(config.gurk_db_path())
                .map_err(|_| anyhow!("failed to convert gurk db path to url"))?,
        };

        debug!(%url, "opening sqlite data storage");
        let sqlite_storage = SqliteStorage::maybe_encrypt_and_open(&url, &passphrase, false)
            .await
            .with_context(|| format!("failed to open sqlite data storage at: {url}"))?;
        Box::new(sqlite_storage)
    };

    sync_from_signal(&*signal_manager, &mut *storage).await;

    let (mut app, mut app_events) = App::try_new(config, signal_manager.clone_boxed(), storage)?;
    app.config_path = config_path;
    app.populate_names_cache().await;

    let (tx, mut rx) = mpsc::channel::<Event>(100);
    let inner_tx = tx.clone();
    local_pool.spawn(move || async move {
        let mut backoff = Backoff::new();
        loop {
            let messages = if !is_online().await {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                continue;
            } else {
                match signal_manager.receive_messages().await {
                    Ok(messages) => {
                        info!("connected and listening for incoming messages");
                        messages
                    }
                    Err(e) => {
                        let e = e.context(
                            "failed to initialize the stream of Signal messages.\n\
                            Maybe the device was unlinked? Please try to restart with \
                            '--relink` flag.",
                        );
                        inner_tx
                            .send(Event::Quit(Some(e)))
                            .await
                            .expect("logic error: events channel closed");
                        return;
                    }
                }
            };

            if forward_messages(messages, &inner_tx, &mut backoff)
                .await
                .is_err()
            {
                return;
            }

            let after = backoff.get();
            error!(?after, "messages channel disconnected. trying to reconnect");
            tokio::time::sleep(after).await;
        }
    });

    enable_raw_mode()?;
    let _raw_mode_guard = scopeguard::guard((), |_| {
        disable_raw_mode().unwrap();
    });

    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    // Clear before spawning the event reader: Terminal::clear queries the cursor position (ESC[6n)
    // and reads the reply back from stdin. Spawned event reader consumes that reply and the query
    // times out.
    terminal.clear()?;

    // Detect the terminal graphics protocol; this also reads the reply from stdin, so it must happen
    // before spawning the event reader. The query blocks for up to 2s, so it runs off the runtime.
    //
    // A terminal that does not answer is not an error: the picker falls back to halfblocks, and
    // only I/O errors disable images. On such a terminal, ratatui-image (11.1) leaves its query
    // thread blocked reading stdin, which swallows the first key press.
    if app.is_images_enabled() {
        match tokio::task::spawn_blocking(ratatui_image::picker::Picker::from_query_stdio).await? {
            Ok(picker) => app.set_image_picker(picker),
            Err(error) => warn!(%error, "inline images disabled: failed to query terminal"),
        }
    }

    // Stored reader so it can be aborted before launching an external editor (otherwise both
    // processes compete for stdin and the editor ends up missing keystrokes).
    let spawn_event_reader = {
        let tx = tx.clone();
        move || {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut reader = EventStream::new().fuse();
                while let Some(event) = reader.next().await {
                    match event {
                        Ok(CEvent::Key(key)) => tx.send(Event::Input(key)).await.unwrap(),
                        Ok(CEvent::Resize(cols, rows)) => {
                            tx.send(Event::Resize { cols, rows }).await.unwrap()
                        }
                        Ok(CEvent::Mouse(button)) => tx.send(Event::Click(button)).await.unwrap(),
                        Ok(CEvent::Paste(content)) => tx.send(Event::Paste(content)).await.unwrap(),
                        _ => (),
                    }
                }
            })
        }
    };
    let mut event_reader_handle = spawn_event_reader();

    let mut res = Ok(()); // result on quit
    let mut next_frame = Instant::now();
    let mut redraw = true;
    let mut last_save_at = Instant::now();

    let tick_tx = tx.clone();
    // Tick to trigger receipt sending
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(RECEIPT_BUDGET);
        loop {
            interval.tick().await;
            if tick_tx.send(Event::Tick).await.is_err() {
                break;
            }
        }
    });

    let mut expire_tick_counter: u64 = 0;

    loop {
        if redraw && Instant::now() >= next_frame {
            app.ensure_message_window_filled();
            if app.should_clear {
                // Don't use Terminal::clear: it queries the cursor position, and the reply is
                // consumed by the running event reader, so the query times out.
                terminal.backend_mut().clear_region(ClearType::All)?;
                terminal.swap_buffers();
                app.should_clear = false;
                app.reset_images();
            }
            terminal.draw(|f| ui::draw(f, &mut app))?;
            let image_commands = app.take_image_commands();
            if !image_commands.is_empty() {
                let backend = terminal.backend_mut();
                backend.write_all(image_commands.as_bytes())?;
                std::io::Write::flush(backend)?;
            }
            next_frame = Instant::now() + FRAME_BUDGET;
            redraw = false;
        }

        let event = select! {
            // Wake for a pending frame even if no more events arrive.
            _ = tokio::time::sleep_until(next_frame), if redraw => continue,
            v = rx.recv() => v,
            v = app_events.recv() => v.map(Event::AppEvent),
        };

        if let Some(event) = &event {
            redraw |= event.requests_redraw(app.catching_up);
        }
        match event {
            Some(Event::CatchingUp(active)) => app.catching_up = active,
            Some(Event::Tick) => {
                app.step_receipts();
                app.expire_typing_indicators();
                expire_tick_counter += 1;
                if expire_tick_counter >= 5 {
                    expire_tick_counter = 0;
                    app.activate_expire_timers();
                    app.expire_messages();
                }
            }
            Some(Event::Click(_)) if app.is_editing_nickname() => {}
            Some(Event::Click(event)) => match event.kind {
                MouseEventKind::Down(MouseButton::Left) if app.is_channel_list_shown() => {
                    let col = event.column;
                    let row = event.row;
                    if let Some(channel_idx) =
                        ui::coords_within_channels_view(terminal.get_frame().area(), col, row)
                            .map(|(_, row)| row as usize)
                            .filter(|&idx| idx < app.channels.items.len())
                    {
                        let old = app.selected_channel_id();
                        app.channels.state.select(Some(channel_idx));
                        let new = app.selected_channel_id();
                        app.swap_channel_draft(old, new);
                        app.on_channel_changed();
                        app.reset_unread_messages();
                    }
                }
                MouseEventKind::ScrollUp => {
                    if app.is_channel_list_shown()
                        && event.column
                            < terminal.get_frame().area().width / ui::CHANNEL_VIEW_RATIO as u16
                    {
                        app.select_previous_channel()
                    } else {
                        app.on_pgup()
                    }
                }
                MouseEventKind::ScrollDown => {
                    if app.is_channel_list_shown()
                        && event.column
                            < terminal.get_frame().area().width / ui::CHANNEL_VIEW_RATIO as u16
                    {
                        app.select_next_channel()
                    } else {
                        app.on_pgdn()
                    }
                }
                _ => {}
            },
            Some(Event::Input(
                event @ KeyEvent {
                    kind: KeyEventKind::Press,
                    ..
                },
            )) => app.on_key(event).await?,
            Some(Event::Input(..)) => {}
            Some(Event::Paste(content)) => {
                let nickname = app.is_editing_nickname();
                let input = app.get_input();
                for c in content.chars().filter(|c| !nickname || !c.is_control()) {
                    input.put_char(c);
                }
            }
            Some(Event::Message(content)) => {
                if let Err(e) = app.on_message(content).await {
                    error!("failed on incoming message: {}", e);
                }
            }
            Some(Event::Resize { .. }) => {
                // will just redraw the app
            }
            Some(Event::Quit(e)) => {
                if let Some(e) = e {
                    res = Err(e);
                };
                break;
            }
            Some(Event::ContactSynced(at)) => {
                let mut metadata = app.storage.metadata();
                metadata.contacts_sync_request_at.replace(at);
                app.storage.store_metadata(&metadata);
                info!(%at, "synced contacts");
            }
            Some(Event::AppEvent(event)) => {
                if let Err(error) = app.handle_event(event) {
                    error!(%error, "failed to handle app event");
                }
            }
            None => {
                break;
            }
        }

        if app.open_editor_requested {
            app.open_editor_requested = false;
            let initial_content = app.input.data.clone();

            // Abort event reader BEFORE releasing the terminal so editor gets
            // exclusive access to stdin (no stolen keystrokes).
            event_reader_handle.abort();
            let _ = event_reader_handle.await;

            execute!(
                terminal.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture
            )?;
            terminal.show_cursor()?;
            disable_raw_mode()?;

            // editor on blocking thread (edit::edit spawns subprocess + waits)
            let edit_result =
                tokio::task::spawn_blocking(move || edit::edit(initial_content)).await?;

            enable_raw_mode()?;
            execute!(
                terminal.backend_mut(),
                EnterAlternateScreen,
                EnableMouseCapture
            )?;
            terminal.clear()?;
            app.reset_images();

            event_reader_handle = spawn_event_reader();
            if let Ok(text) = edit_result {
                let text = text.trim_end_matches('\n').to_string();
                app.input.data = text;
                app.input.on_end();
            }
        }

        if last_save_at.elapsed() > SAVE_BUDGET || app.should_quit {
            app.storage.save();
            last_save_at = Instant::now();
        }

        if app.should_quit {
            break;
        }
    }

    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )
    .unwrap();
    terminal.show_cursor().unwrap();

    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use presage::libsignal_service::{
        content::{ContentBody, Metadata},
        protocol::{DeviceId, ServiceId},
    };
    use uuid::Uuid;

    fn message() -> Received {
        let now = Utc::now();
        Received::Content(Box::new(Content {
            metadata: Metadata {
                sender: ServiceId::Aci(Uuid::new_v4().into()),
                destination: ServiceId::Aci(Uuid::new_v4().into()),
                sender_device: DeviceId::new(1).unwrap(),
                pni_verified: None,
                client_timestamp: now,
                server_timestamp: now,
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
            body: ContentBody::DataMessage(Default::default()),
        }))
    }

    #[tokio::test]
    async fn suspend_background_redraws_until_queue_empty() {
        let (tx, mut rx) = mpsc::channel(8);
        let stream = tokio_stream::iter([message(), Received::QueueEmpty, message()]);
        forward_messages(stream, &tx, &mut Backoff::new())
            .await
            .unwrap();

        assert!(matches!(rx.try_recv(), Ok(Event::CatchingUp(true))));
        let queued = rx.try_recv().unwrap();
        assert!(matches!(queued, Event::Message(_)));
        assert!(!queued.requests_redraw(true));
        assert!(!Event::Tick.requests_redraw(true));
        assert!(Event::Paste("hello".into()).requests_redraw(true));
        assert!(Event::Resize { cols: 80, rows: 24 }.requests_redraw(true));

        let finished = rx.try_recv().unwrap();
        assert!(matches!(finished, Event::CatchingUp(false)));
        assert!(finished.requests_redraw(true));
        let live = rx.try_recv().unwrap();
        assert!(matches!(live, Event::Message(_)));
        assert!(live.requests_redraw(false));
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn interrupted_catch_up_resumes_rendering_before_reconnect() {
        let (tx, mut rx) = mpsc::channel(8);
        for _ in 0..2 {
            forward_messages(tokio_stream::iter([message()]), &tx, &mut Backoff::new())
                .await
                .unwrap();
            assert!(matches!(rx.try_recv(), Ok(Event::CatchingUp(true))));
            assert!(matches!(rx.try_recv(), Ok(Event::Message(_))));
            assert!(matches!(rx.try_recv(), Ok(Event::CatchingUp(false))));
        }
    }
}
