use crate::{
    api::Api,
    artwork::Artwork,
    config,
    downloads::{Acquisition, Download, Phase},
    model::{Item, Song, View, home_items},
    player::{Playback, Player, PlayerEvent},
    playlists::{PlaylistChoice, PlaylistDialog, PlaylistTarget, PlaylistWriteIncomplete},
    theme::Theme,
};
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

pub const NAV: &[&str] = &[
    "Home",
    "Search",
    "Artists",
    "Songs",
    "Playlists",
    "Genres",
    "Discover",
    "Stations",
    "Queue",
    "History",
];
#[derive(Clone)]
enum Job {
    Load(u64, View, bool),
    Star(Song, bool),
    Acquisitions,
    PlaylistChoices(u64),
    PlaylistAdd(u64, PlaylistTarget, Vec<String>),
    ResolveLibrary(String, String),
}
enum Reply {
    Loaded(u64, Result<Vec<Item>>),
    Starred(Box<Song>, bool, Result<()>),
    Acquisitions(Result<Option<Vec<Acquisition>>>),
    PlaylistChoices(u64, Result<Vec<PlaylistChoice>>),
    PlaylistAdded(u64, PlaylistTarget, Result<()>),
    LibraryResolved(String, Result<Option<Box<Song>>>),
    NowPlayingFailed(String, anyhow::Error),
}
enum StarRequest {
    Sent(&'static str),
    Skipped(String),
    WorkerUnavailable,
}
#[derive(Default, Serialize, Deserialize)]
struct Session {
    #[serde(default)]
    theme: Theme,
    queue: Vec<Song>,
    #[serde(default)]
    listening_history: Vec<Song>,
    volume: u8,
    #[serde(default)]
    library_only: bool,
}

pub struct App {
    pub artwork: Artwork,
    pub theme: Theme,
    pub library_only: bool,
    pub view: View,
    pub items: Vec<Item>,
    pub table: TableState,
    visual_anchor: Option<usize>,
    pub nav: usize,
    pub sidebar: bool,
    pub queue: Vec<Song>,
    pub current: Option<usize>,
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub volume: u8,
    pub repeat: bool,
    pub status: String,
    pub input: Option<String>,
    pub server_search: bool,
    search_selection: Option<usize>,
    pub help: bool,
    pub help_scroll: u16,
    pub loading: bool,
    pub load_error: Option<String>,
    pub quit: bool,
    pub downloads: HashMap<String, Download>,
    pub playlist_dialog: Option<PlaylistDialog>,
    playlist_generation: u64,
    library_copies: HashMap<String, Song>,
    acquisition_poll_pending: bool,
    next_acquisition_poll: Instant,
    back_stack: Vec<(View, Vec<Item>, usize, bool)>,
    listening_history: Vec<Song>,
    pending_history: Option<Song>,
    queue_play_tokens: Vec<String>,
    history_ready: bool,
    now_playing: Option<Sender<String>>,
    tx: Sender<Job>,
    rx: Receiver<Reply>,
    generation: u64,
    api: Arc<Api>,
    player: Option<Box<dyn Playback>>,
    last_g: Option<Instant>,
    session_path: Option<PathBuf>,
}

impl App {
    /// Server requests run off the UI thread; generations discard stale navigation responses.
    pub fn new(api: Arc<Api>, volume: u8) -> Self {
        let (tx, jobs) = mpsc::channel();
        let (results, rx) = mpsc::channel();
        let jobs = Arc::new(std::sync::Mutex::new(jobs));
        for _ in 0..3 {
            let jobs = Arc::clone(&jobs);
            let api = Arc::clone(&api);
            let results = results.clone();
            std::thread::spawn(move || {
                loop {
                    let job = jobs.lock().unwrap().recv();
                    let Ok(job) = job else {
                        break;
                    };
                    let reply = match job {
                        Job::Load(id, view, library_only) => {
                            Reply::Loaded(id, api.load_with_mode(&view, library_only))
                        }
                        Job::Acquisitions => Reply::Acquisitions(api.acquisitions()),
                        Job::ResolveLibrary(source, id) => Reply::LibraryResolved(
                            source,
                            api.library_song(&id).map(|song| song.map(Box::new)),
                        ),
                        Job::PlaylistChoices(id) => {
                            Reply::PlaylistChoices(id, api.playlist_choices())
                        }
                        Job::PlaylistAdd(id, target, songs) => {
                            let result = api.add_to_playlist(&target, &songs);
                            Reply::PlaylistAdded(id, target, result)
                        }
                        Job::Star(song, add) => {
                            let result = api
                                .call(
                                    if add { "star" } else { "unstar" },
                                    &[("id", song.id.clone())],
                                )
                                .map(|_| ());
                            Reply::Starred(Box::new(song), add, result)
                        }
                    };
                    if results.send(reply).is_err() {
                        break;
                    }
                }
            });
        }

        let session_path = config::directory().join(format!("session-{}.json", api.session_key()));
        let (now_playing, tracks) = mpsc::channel::<String>();
        let playback_api = Arc::clone(&api);
        std::thread::spawn(move || {
            while let Ok(id) = tracks.recv() {
                // Serialize announcements and skip tracks superseded during a slow request.
                let id = tracks.try_iter().last().unwrap_or(id);
                if let Err(error) = playback_api.report_now_playing(&id)
                    && results.send(Reply::NowPlayingFailed(id, error)).is_err()
                {
                    break;
                }
            }
        });
        let mut app = Self::with_channels(api, volume, Some(session_path), tx, rx);
        app.now_playing = Some(now_playing);
        if app
            .queue
            .iter()
            .chain(&app.listening_history)
            .any(|song| song.is_external)
        {
            app.acquisition_poll_pending = app.tx.send(Job::Acquisitions).is_ok();
        }
        app
    }

    /// Share state initialization with tests without connecting test state to audio or disk.
    fn with_channels(
        api: Arc<Api>,
        volume: u8,
        session_path: Option<PathBuf>,
        tx: Sender<Job>,
        rx: Receiver<Reply>,
    ) -> Self {
        let session = session_path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|s| serde_json::from_slice::<Session>(&s).ok());
        let saved_volume = session.as_ref().map(|s| s.volume).unwrap_or(volume);
        let saved_theme = session.as_ref().map(|s| s.theme).unwrap_or_default();
        let mut listening_history = session
            .as_ref()
            .map(|s| s.listening_history.clone())
            .unwrap_or_default();
        listening_history.truncate(1000);
        let mut app = Self {
            artwork: Artwork::default(),
            theme: saved_theme,
            library_only: session.as_ref().is_some_and(|s| s.library_only),
            view: View::Home,
            items: vec![],
            table: TableState::default().with_selected(0),
            visual_anchor: None,
            nav: 0,
            sidebar: false,
            queue: session.map(|s| s.queue).unwrap_or_default(),
            current: None,
            position: 0.,
            duration: 0.,
            paused: false,
            volume: saved_volume.min(100),
            repeat: false,
            status: "Connecting…".into(),
            input: None,
            server_search: false,
            search_selection: None,
            help: false,
            help_scroll: 0,
            loading: false,
            load_error: None,
            quit: false,
            downloads: HashMap::new(),
            playlist_dialog: None,
            playlist_generation: 0,
            library_copies: HashMap::new(),
            acquisition_poll_pending: false,
            next_acquisition_poll: Instant::now(),
            back_stack: vec![],
            listening_history,
            pending_history: None,
            queue_play_tokens: vec![],
            history_ready: false,
            now_playing: None,
            tx,
            rx,
            generation: 0,
            api,
            player: None,
            last_g: None,
            session_path,
        };
        if app.library_only {
            app.prune_external_queue();
        }
        app.load();
        app
    }
    #[cfg(test)]
    pub fn for_tests() -> Self {
        let api = Arc::new(
            Api::new(crate::config::Config {
                server: "http://127.0.0.1:1".into(),
                api_key: "test-key".into(),
                ..Default::default()
            })
            .unwrap(),
        );
        let (tx, _jobs) = mpsc::channel();
        let (_results, rx) = mpsc::channel();
        let mut app = Self::with_channels(api, 70, None, tx, rx);
        app.player = Some(Box::new(crate::test_support::TestPlayback::default()));
        app
    }
    fn load(&mut self) {
        self.visual_anchor = None;
        self.load_error = None;
        self.generation += 1;
        self.table.select(Some(0));
        if matches!(self.view, View::Home) {
            self.items = home_items();
            self.loading = false;
            self.status = "Choose a Home section · j/k move · Enter opens".into();
        } else if matches!(self.view, View::History) {
            self.items = self
                .listening_history
                .iter()
                .cloned()
                .map(Item::Song)
                .collect();
            self.filter_visible_items();
            self.loading = false;
            self.status = "Recently played songs · newest first · a adds to a playlist".into();
        } else if matches!(self.view, View::Queue) {
            self.items = self.queue.iter().cloned().map(Item::Song).collect();
            self.table.select(Some(
                self.current
                    .unwrap_or(0)
                    .min(self.queue.len().saturating_sub(1)),
            ));
            self.loading = false;
        } else {
            self.items.clear();
            self.loading = true;
            self.status = "Loading…".into();
            let _ = self.tx.send(Job::Load(
                self.generation,
                self.view.clone(),
                self.library_only,
            ));
        }
    }
    /// Keep visited collections so backing out does not require another network call.
    fn navigate(&mut self, view: View) {
        self.back_stack.push((
            self.view.clone(),
            self.items.clone(),
            self.table.selected().unwrap_or(0),
            self.library_only,
        ));
        self.view = view;
        self.sidebar = false;
        self.load();
    }
    fn back(&mut self) {
        self.visual_anchor = None;
        if let Some((view, items, selection, library_only)) = self.back_stack.pop() {
            if library_only && !self.library_only {
                self.view = view;
                self.load();
                return;
            }
            self.generation += 1;
            self.loading = false;
            self.view = view;
            self.load_error = None;
            self.items = items;
            self.filter_visible_items();
            self.table.select(Some(selection));
            self.clamp_selection();
            if matches!(self.view, View::Queue) {
                self.refresh_queue();
            } else if matches!(self.view, View::History) {
                self.refresh_listening_history();
            }
        }
    }
    fn refresh_queue(&mut self) {
        self.sync_play_tokens();
        if matches!(self.view, View::Queue) {
            self.visual_anchor = None;
            self.items = self.queue.iter().cloned().map(Item::Song).collect();
        }
        self.clamp_selection();
    }
    /// Apply the mode again when cached or in-flight results reach the browser.
    fn filter_visible_items(&mut self) {
        if self.library_only {
            self.items
                .retain(|item| !matches!(item, Item::Song(song) if song.is_external));
        }
    }
    /// Keep queue indices and playback tokens attached to their retained library entries.
    fn prune_external_queue(&mut self) {
        self.sync_play_tokens();
        let mut current = None;
        let mut index = 0;
        let mut tokens = std::mem::take(&mut self.queue_play_tokens).into_iter();
        self.queue.retain(|song| {
            let token = tokens.next().unwrap();
            let keep = !song.is_external;
            if keep {
                if self.current == Some(index) {
                    current = Some(self.queue_play_tokens.len());
                }
                self.queue_play_tokens.push(token);
            }
            index += 1;
            keep
        });
        if self.current.is_some() && current.is_none() {
            self.command(json!(["stop"]));
            self.pending_history = None;
            self.history_ready = false;
            self.position = 0.;
            self.duration = 0.;
            self.paused = false;
        }
        self.current = current;
    }
    fn toggle_library_only(&mut self) {
        self.library_only = !self.library_only;
        if self.library_only {
            self.prune_external_queue();
        }
        self.load();
        self.status = if self.library_only {
            "Library only · m includes online songs".into()
        } else {
            "Library and online songs · m switches to library only".into()
        };
        self.save();
    }
    fn clamp_selection(&mut self) {
        self.table.select(Some(
            self.table
                .selected()
                .unwrap_or(0)
                .min(self.items.len().saturating_sub(1)),
        ));
    }
    fn move_selection(&mut self, delta: isize) {
        if self.sidebar {
            self.nav = self.nav.saturating_add_signed(delta).min(NAV.len() - 1);
        } else {
            self.table.select(Some(
                self.table
                    .selected()
                    .unwrap_or(0)
                    .saturating_add_signed(delta)
                    .min(self.items.len().saturating_sub(1)),
            ));
        }
    }
    fn select_nav(&mut self) {
        self.visual_anchor = None;
        let view = match self.nav {
            0 => View::Home,
            2 => View::Artists,
            1 => {
                self.server_search = true;
                self.input = Some(String::new());
                self.sidebar = false;
                return;
            }
            3 => View::Songs { offset: 0 },
            4 => View::Playlists,
            5 => View::Genres,
            6 => View::Discover,
            7 => View::Stations,
            8 => View::Queue,
            _ => View::History,
        };
        self.navigate(view);
    }
    fn open(&mut self) {
        self.visual_anchor = None;
        if self.sidebar {
            self.select_nav();
            return;
        }
        let Some(item) = self.items.get(self.table.selected().unwrap_or(0)).cloned() else {
            return;
        };
        match item {
            Item::HomeSection(section) => self.navigate(section.view()),
            Item::Song(_) => {
                let index = self.table.selected().unwrap_or(0);
                if matches!(self.view, View::Queue) {
                    self.play(index);
                } else {
                    let songs: Vec<_> = self
                        .items
                        .iter()
                        .filter_map(|i| {
                            if let Item::Song(s) = i
                                && (!self.library_only || !s.is_external)
                            {
                                Some(s.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                    self.queue = songs;
                    self.queue_play_tokens.clear();
                    self.play(index);
                    self.save();
                }
            }
            Item::Album { id, .. } => self.navigate(View::Album(id)),
            Item::Artist { id, .. } => self.navigate(View::Artist(id)),
            Item::Playlist { id, .. } => self.navigate(View::Playlist(id)),
            Item::Genre(g) => self.navigate(View::Genre(g)),
            Item::Station { id, .. } => self.navigate(View::Station(id)),
        }
    }
    fn selected_song(&self) -> Option<Song> {
        match self.items.get(self.table.selected().unwrap_or(0)) {
            Some(Item::Song(s)) if !self.library_only || !s.is_external => Some(s.clone()),
            _ => None,
        }
    }
    /// Bound the song selection by its starting row and the current cursor.
    pub fn visual_range(&self) -> Option<RangeInclusive<usize>> {
        let anchor = self.visual_anchor?;
        let cursor = self.table.selected()?;
        let last = anchor.max(cursor);
        (last < self.items.len()).then_some(anchor.min(cursor)..=last)
    }

    /// Apply a song action to the highlighted range, or to the cursor in normal mode.
    fn take_action_songs(&mut self) -> Vec<Song> {
        let Some(range) = self.visual_range() else {
            return self.selected_song().into_iter().collect();
        };
        self.visual_anchor = None;
        self.items[range]
            .iter()
            .filter_map(|item| match item {
                Item::Song(song) if !self.library_only || !song.is_external => Some(song.clone()),
                _ => None,
            })
            .collect()
    }
    /// Every queue occurrence owns a stable play identity, even when duplicate songs are reordered.
    fn sync_play_tokens(&mut self) {
        self.queue_play_tokens.truncate(self.queue.len());
        while self.queue_play_tokens.len() < self.queue.len() {
            self.queue_play_tokens
                .push(format!("{:032x}.0", rand::random::<u128>()));
        }
    }
    /// Resolve streams only at playback time so restored queues never reuse expired tokens.
    fn play(&mut self, index: usize) {
        let Some(song) = self.queue.get(index).cloned() else {
            return;
        };
        if self.library_only && song.is_external {
            self.status = "Library-only mode: external playback is disabled. Press m to include online songs.".into();
            return;
        }
        if self.player.is_none() {
            match Player::start(self.volume) {
                Ok(player) => self.player = Some(Box::new(player)),
                Err(e) => {
                    self.status = e.to_string();
                    return;
                }
            }
        }
        if matches!(self.view, View::Queue)
            && self.visual_anchor.is_none()
            && self.table.selected() == self.current
        {
            self.table.select(Some(index));
        }
        self.sync_play_tokens();
        self.pending_history = Some(song.clone());
        self.history_ready = false;
        self.current = Some(index);
        self.position = 0.;
        self.duration = song.duration as f64;
        self.paused = false;
        self.status = format!("{} · {}", song.title, song.artist);
        match self.api.url(
            "stream",
            &[
                ("id", song.id),
                ("format", "raw".into()),
                ("octoPlay", self.queue_play_tokens[index].clone()),
            ],
        ) {
            Ok(url) => {
                self.command(json!(["loadfile", url.as_str(), "replace"]));
                self.command(json!(["set_property", "pause", false]));
            }
            Err(e) => {
                self.status = e.to_string();
                self.current = None;
                self.pending_history = None;
            }
        }
    }
    fn command(&mut self, value: serde_json::Value) {
        if let Some(player) = &mut self.player
            && let Err(e) = player.command(value)
        {
            self.status = e.to_string();
        }
    }
    fn next(&mut self, delta: isize) {
        if let Some(index) = self.current {
            let next = index as isize + delta;
            if next >= 0 && (next as usize) < self.queue.len() {
                self.play(next as usize);
            } else if self.repeat && !self.queue.is_empty() {
                self.play(0);
            } else {
                self.current = None;
                self.pending_history = None;
                self.history_ready = false;
                self.command(json!(["stop"]));
                self.status = "Queue finished".into();
            }
        } else if !self.queue.is_empty() {
            self.play(0);
        }
    }
    /// Apply background results and playback events between terminal frames.
    pub fn tick(&mut self) {
        while let Ok(reply) = self.rx.try_recv() {
            match reply {
                Reply::Loaded(id, result) if id == self.generation => {
                    self.loading = false;
                    match result {
                        Ok(mut items) => {
                            for item in &mut items {
                                Self::apply_library_item(item, &self.library_copies);
                            }
                            self.items = items;
                            self.filter_visible_items();
                            self.find_in_view();
                            self.load_error = None;
                            self.status = format!(
                                "{} results · Enter opens or plays · ? help",
                                self.items.len()
                            );
                        }
                        Err(e) => {
                            self.load_error = Some(e.to_string());
                            self.status = e.to_string();
                        }
                    }
                }
                Reply::LibraryResolved(source, result) => {
                    if let Some(download) = self.downloads.get_mut(&source) {
                        download.resolve_pending = false;
                        download.next_resolve = Instant::now()
                            + Duration::from_secs(if result.is_err() { 15 } else { 5 });
                    }
                    if let Ok(Some(song)) = result {
                        self.install_library_copy(source, *song);
                    }
                }
                Reply::NowPlayingFailed(id, error)
                    if self
                        .current
                        .and_then(|index| self.queue.get(index))
                        .is_some_and(|song| song.id == id) =>
                {
                    self.status = format!("Now Playing report failed ({error})");
                }
                Reply::PlaylistChoices(id, result) => {
                    if let Some(dialog) = &mut self.playlist_dialog
                        && dialog.id == id
                    {
                        dialog.loading = false;
                        match result {
                            Ok(choices) => dialog.choices = choices,
                            Err(e) => dialog.error = Some(e.to_string()),
                        }
                    }
                }
                Reply::PlaylistAdded(id, target, result) => {
                    if self
                        .playlist_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.id == id)
                    {
                        let incomplete = result
                            .as_ref()
                            .is_err_and(|error| error.is::<PlaylistWriteIncomplete>());
                        let showing_target = matches!(self.view, View::Playlists)
                            || matches!((&self.view, &target), (View::Playlist(view_id), PlaylistTarget::Existing { id, .. }) if view_id == id);
                        if showing_target && (result.is_ok() || incomplete) {
                            self.load();
                        }
                        match result {
                            Ok(()) => {
                                let count = self.playlist_dialog.as_ref().unwrap().songs.len();
                                self.playlist_dialog = None;
                                self.status = if count == 1 {
                                    format!("Song added to playlist: {}", target.name())
                                } else {
                                    format!("{count} songs added to playlist: {}", target.name())
                                };
                            }
                            Err(e) => {
                                let dialog = self.playlist_dialog.as_mut().unwrap();
                                dialog.saving = false;
                                dialog.write_incomplete = incomplete;
                                dialog.error = Some(e.to_string());
                            }
                        }
                    }
                }
                Reply::Starred(song, add, result) => match result {
                    Ok(()) => {
                        if song.is_external && add {
                            self.downloads
                                .entry(song.id.clone())
                                .or_insert_with(Download::requesting)
                                .phase = Phase::Requested;
                            self.next_acquisition_poll = Instant::now();
                        }
                        for item in &mut self.items {
                            if let Item::Song(s) = item
                                && s.id == song.id
                            {
                                s.starred = add.then(|| "starred".into());
                            }
                        }
                        for s in &mut self.queue {
                            if s.id == song.id {
                                s.starred = add.then(|| "starred".into());
                            }
                        }
                        self.save();
                        self.status = if song.is_external && add {
                            "Download requested; the library copy will be resolved automatically"
                                .into()
                        } else {
                            "Favorite updated".into()
                        };
                    }
                    Err(e) => {
                        if let Some(download) = self.downloads.get_mut(&song.id) {
                            download.phase = Phase::Failed;
                        }
                        self.status = e.to_string();
                    }
                },
                Reply::Acquisitions(result) => {
                    self.acquisition_poll_pending = false;
                    self.next_acquisition_poll =
                        Instant::now() + Duration::from_secs(if result.is_err() { 15 } else { 3 });
                    match result {
                        Ok(Some(entries)) => {
                            // Recover completed acquisitions for external entries restored in the saved queue.
                            for song in self
                                .queue
                                .iter()
                                .chain(&self.listening_history)
                                .filter(|song| song.is_external)
                            {
                                if self.downloads.contains_key(&song.id) {
                                    continue;
                                }
                                let id = song.id.strip_prefix("find:").unwrap_or(&song.id);
                                if let Some(entry) = entries
                                    .iter()
                                    .filter(|e| e.id == id)
                                    .max_by_key(|e| e.started_at.as_deref().unwrap_or(""))
                                {
                                    let mut download = Download::requesting();
                                    download.update(entry);
                                    self.downloads.insert(song.id.clone(), download);
                                }
                            }
                            for (id, download) in &mut self.downloads {
                                if !download.pollable() {
                                    continue;
                                }
                                let id = id.strip_prefix("find:").unwrap_or(id);
                                if let Some(entry) = entries
                                    .iter()
                                    .filter(|entry| entry.id == id)
                                    .max_by_key(|entry| entry.started_at.as_deref().unwrap_or(""))
                                {
                                    download.update(entry);
                                } else if download.last_seen.elapsed() > Duration::from_secs(60) {
                                    download.unavailable = true;
                                }
                            }
                        }
                        Ok(None) => {
                            for download in self.downloads.values_mut().filter(|d| d.pollable()) {
                                download.unavailable = true;
                            }
                        }
                        Err(_) => {}
                    }
                }
                _ => {}
            }
        }
        if !self.acquisition_poll_pending
            && Instant::now() >= self.next_acquisition_poll
            && self.downloads.values().any(Download::pollable)
        {
            self.acquisition_poll_pending = self.tx.send(Job::Acquisitions).is_ok();
        }
        for (source, download) in &mut self.downloads {
            if download.phase == Phase::Done
                && !download.library_resolved
                && !download.resolve_pending
                && Instant::now() >= download.next_resolve
            {
                let id = download
                    .library_id
                    .clone()
                    .unwrap_or_else(|| source.strip_prefix("find:").unwrap_or(source).into());
                download.resolve_pending = self
                    .tx
                    .send(Job::ResolveLibrary(source.clone(), id))
                    .is_ok();
            }
        }
        let events: Vec<_> = self
            .player
            .as_ref()
            .map(|p| p.drain_events())
            .unwrap_or_default();
        for event in events {
            match event {
                PlayerEvent::Loaded => self.history_ready = true,
                PlayerEvent::Position(p) => {
                    self.position = p.max(0.);
                    if p > 0.
                        && self.history_ready
                        && !self.paused
                        && let Some(song) = self.pending_history.take()
                    {
                        if !song.is_external
                            && !song.id.is_empty()
                            && let Some(reporter) = &self.now_playing
                        {
                            let _ = reporter.send(song.id.clone());
                        }
                        self.record_play(song);
                    }
                }
                PlayerEvent::Duration(d) => self.duration = d.max(0.),
                PlayerEvent::Paused(p) => self.paused = p,
                PlayerEvent::Finished => self.next(1),
                PlayerEvent::Error(e) => {
                    self.status = e;
                    self.current = None;
                    self.pending_history = None;
                    self.history_ready = false;
                }
            }
        }
        let cover = self
            .current
            .and_then(|i| self.queue.get(i))
            .and_then(|s| Item::Song(s.clone()).cover());
        self.artwork.set_background(self.theme.palette().bg);
        self.artwork.update(cover);
    }

    /// Keep recently heard songs unique and newest first, independently of the playback queue.
    fn record_play(&mut self, mut song: Song) {
        if let Some(library) = self.library_copies.get(&song.id) {
            song = library.clone();
        }
        self.listening_history
            .retain(|previous| previous.id != song.id);
        self.listening_history.insert(0, song);
        self.listening_history.truncate(1000);
        if matches!(self.view, View::History) {
            self.refresh_listening_history();
        }
        self.save();
    }
    fn refresh_listening_history(&mut self) {
        self.visual_anchor = None;
        let selected = self.selected_song().map(|s| s.id);
        self.items = self
            .listening_history
            .iter()
            .cloned()
            .map(Item::Song)
            .collect();
        self.filter_visible_items();
        self.table.select(Some(
            selected
                .and_then(|id| {
                    self.items
                        .iter()
                        .position(|item| matches!(item, Item::Song(song) if song.id == id))
                })
                .unwrap_or(0),
        ));
    }
    fn apply_library_item(item: &mut Item, copies: &HashMap<String, Song>) {
        if let Item::Song(song) = item
            && let Some(library) = copies.get(&song.id)
        {
            *song = library.clone();
        }
    }
    /// Replace every cached copy by server ID, preserving queue order and the active mpv stream.
    fn install_library_copy(&mut self, source: String, mut song: Song) {
        if song.is_external || song.id.is_empty() {
            return;
        }
        // Keep recommendation provenance; it is independent of where playback comes from.
        if song.octo_suggested_by.is_none() {
            song.octo_suggested_by = self
                .queue
                .iter()
                .find(|s| s.id == source)
                .and_then(|s| s.octo_suggested_by.clone())
                .or_else(|| {
                    self.items.iter().find_map(|item| match item {
                        Item::Song(s) if s.id == source => s.octo_suggested_by.clone(),
                        _ => None,
                    })
                });
        }
        self.library_copies.insert(source.clone(), song.clone());
        if let Some(download) = self.downloads.get_mut(&source) {
            download.library_resolved = true;
        }
        for item in &mut self.items {
            Self::apply_library_item(item, &self.library_copies);
        }
        for queued in &mut self.queue {
            if let Some(library) = self.library_copies.get(&queued.id) {
                *queued = library.clone();
            }
        }
        for played in &mut self.listening_history {
            if let Some(library) = self.library_copies.get(&played.id) {
                *played = library.clone();
            }
        }
        let mut seen = HashSet::new();
        self.listening_history
            .retain(|song| seen.insert(song.id.clone()));
        if let Some(pending) = &mut self.pending_history
            && let Some(library) = self.library_copies.get(&pending.id)
        {
            *pending = library.clone();
        }
        for (_, items, _, _) in &mut self.back_stack {
            for item in items {
                Self::apply_library_item(item, &self.library_copies);
            }
        }
        if let Some(dialog) = &mut self.playlist_dialog {
            for pending in dialog.songs.iter_mut().filter(|s| s.id == source) {
                *pending = song.clone();
            }
            if let Some(target) = dialog.pending_target.take() {
                self.submit_playlist(target);
            }
        }
        self.save();
    }
    /// Persist only song metadata; signed stream URLs and credentials never enter the session.
    pub fn save(&mut self) {
        let Some(path) = &self.session_path else {
            return;
        };
        let result = (|| -> Result<()> {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
            std::fs::write(
                &temp,
                serde_json::to_vec(&Session {
                    queue: self.queue.clone(),
                    listening_history: self.listening_history.clone(),
                    theme: self.theme,
                    library_only: self.library_only,
                    volume: self.volume,
                })?,
            )?;
            std::fs::rename(temp, path)?;
            Ok(())
        })();
        if result.is_err() {
            self.status = "Could not save queue to configuration directory".into();
        }
    }
    /// Capture the songs before opening the modal so playback cannot change the selection.
    fn open_playlist_dialog(&mut self) {
        let songs = self.take_action_songs();
        if songs.is_empty() {
            self.status = "Select a song to add to a playlist".into();
            return;
        }
        self.playlist_generation += 1;
        let mut dialog = PlaylistDialog::new(self.playlist_generation, songs);
        if self.tx.send(Job::PlaylistChoices(dialog.id)).is_err() {
            dialog.loading = false;
            dialog.error = Some("Cannot load playlists: server worker unavailable".into());
        }
        self.playlist_dialog = Some(dialog);
    }
    /// Modal input stays isolated from browsing, playback shortcuts and duplicate submissions.
    fn playlist_key(&mut self, key: KeyEvent) {
        let dialog = self.playlist_dialog.as_mut().unwrap();
        if dialog.saving {
            if key.code == KeyCode::Esc && dialog.pending_target.is_some() {
                self.playlist_dialog = None;
            }
            return;
        }
        if dialog.write_incomplete {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                self.playlist_dialog = None;
            }
            return;
        }
        if let Some(name) = &mut dialog.new_name {
            match key.code {
                KeyCode::Esc => {
                    dialog.new_name = None;
                    dialog.error = None;
                    return;
                }
                KeyCode::Backspace => {
                    name.pop();
                    return;
                }
                KeyCode::Char(c) => {
                    name.push(c);
                    dialog.error = None;
                    return;
                }
                KeyCode::Enter => {}
                _ => return,
            }
        } else {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.playlist_dialog = None;
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    dialog.selected = (dialog.selected + 1).min(dialog.choices.len());
                    dialog.error = None;
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    dialog.selected = dialog.selected.saturating_sub(1);
                    dialog.error = None;
                    return;
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    dialog.selected = 0;
                    return;
                }
                KeyCode::Char('G') | KeyCode::End => {
                    dialog.selected = dialog.choices.len();
                    return;
                }
                KeyCode::Char('n') => {
                    dialog.new_name = Some(String::new());
                    dialog.error = None;
                    return;
                }
                KeyCode::Enter if dialog.selected == 0 => {
                    dialog.new_name = Some(String::new());
                    dialog.error = None;
                    return;
                }
                KeyCode::Enter => {}
                _ => return,
            }
        }
        let target = if let Some(name) = &dialog.new_name {
            let name = name.trim();
            if name.is_empty() {
                dialog.error = Some("Enter a playlist name".into());
                return;
            }
            PlaylistTarget::New { name: name.into() }
        } else {
            let Some(choice) = dialog.choices.get(dialog.selected.saturating_sub(1)) else {
                return;
            };
            if let Some(error) = choice.addition_error() {
                dialog.error = Some(error.into());
                return;
            }
            PlaylistTarget::Existing {
                id: choice.id.clone(),
                name: choice.name.clone(),
            }
        };
        self.submit_playlist(target);
    }

    /// Wait for any completed acquisitions to resolve before sending the entire batch.
    fn submit_playlist(&mut self, target: PlaylistTarget) {
        let dialog = self.playlist_dialog.as_mut().unwrap();
        dialog.error = None;
        if dialog.songs.iter().any(|song| {
            self.downloads
                .get(&song.id)
                .is_some_and(|d| d.phase == Phase::Done && !d.library_resolved)
        }) {
            dialog.pending_target = Some(target);
            dialog.saving = true;
            return;
        }
        let ids = dialog.songs.iter().map(|song| song.id.clone()).collect();
        dialog.saving = self
            .tx
            .send(Job::PlaylistAdd(dialog.id, target, ids))
            .is_ok();
        if !dialog.saving {
            dialog.error = Some("Cannot add to playlist: server worker unavailable".into());
        }
    }
    /// Find the first matching loaded row without changing the collection or calling the server.
    fn find_in_view(&mut self) {
        if self.server_search {
            return;
        }
        let Some(query) = &self.input else {
            return;
        };
        let query = query.to_lowercase();
        if query.is_empty() {
            self.table.select(self.search_selection);
            self.clamp_selection();
        } else if let Some(index) = self.items.iter().position(|item| {
            item.title().to_lowercase().contains(&query)
                || item.detail().to_lowercase().contains(&query)
        }) {
            self.table.select(Some(index));
        }
    }

    /// Reuse one acquisition per server song ID even when the range contains duplicates.
    fn update_stars(&mut self, action: char) {
        let songs = self.take_action_songs();
        let total = songs.len();
        let mut seen = HashSet::new();
        let mut sent = 0;
        let mut failed = 0;
        for song in songs {
            if !seen.insert(song.id.clone()) {
                continue;
            }
            match self.request_star(song, action) {
                StarRequest::Sent(status) => {
                    sent += 1;
                    self.status = status.into();
                }
                StarRequest::Skipped(status) => self.status = status,
                StarRequest::WorkerUnavailable => {
                    failed += 1;
                    self.status = "Could not send request to server worker".into();
                }
            }
        }
        if total > 1 {
            let skipped = total - sent - failed;
            let operation = if action == 'd' {
                "Downloads"
            } else {
                "Updates"
            };
            self.status =
                format!("{operation} requested: {sent} · skipped: {skipped} · failed: {failed}");
        }
    }

    /// Track queued acquisitions immediately so repeated commands do not send them again.
    fn request_star(&mut self, song: Song, action: char) -> StarRequest {
        if action == 'd' && !song.is_external {
            return StarRequest::Skipped("Already in library".into());
        }
        let download = song.is_external && matches!(action, 'd' | '+');
        let add = matches!(action, '+' | 'd') || song.starred.is_none();
        if song.is_external && add {
            if let Some(existing) = self.downloads.get(&song.id) {
                if existing.in_flight() && !existing.unavailable {
                    return StarRequest::Skipped(format!("Download: {}", existing.detail()));
                }
                if existing.phase == Phase::Done {
                    return StarRequest::Skipped(
                        "Downloaded; waiting for the indexed library copy".into(),
                    );
                }
            }
            self.downloads
                .insert(song.id.clone(), Download::requesting());
        }
        let id = song.id.clone();
        if self.tx.send(Job::Star(song, add)).is_err() {
            if let Some(download) = self.downloads.get_mut(&id) {
                download.phase = Phase::Failed;
            }
            return StarRequest::WorkerUnavailable;
        }
        StarRequest::Sent(if download {
            "Requesting download to server library…"
        } else {
            "Updating server…"
        })
    }

    /// Remove queue entries and their playback tokens together, keeping the active entry aligned.
    fn remove_queue_songs(&mut self) {
        let cursor = self.table.selected().unwrap_or(0);
        let range = self.visual_range().unwrap_or(cursor..=cursor);
        self.visual_anchor = None;
        let first = *range.start();
        let last = *range.end();
        if last >= self.queue.len() {
            return;
        }
        self.sync_play_tokens();
        self.queue_play_tokens.drain(range.clone());
        self.queue.drain(range.clone());
        if let Some(current) = self.current {
            if range.contains(&current) {
                self.current = None;
                self.command(json!(["stop"]));
            } else if current > last {
                self.current = Some(current - (last - first + 1));
            }
        }
        self.table.select(Some(first));
        self.refresh_queue();
        self.save();
    }
    /// Input mode consumes text before normal Vim-style command dispatch.
    pub fn key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        if self.playlist_dialog.is_some() {
            self.playlist_key(key);
            return;
        }
        if let Some(input) = &mut self.input {
            match key.code {
                KeyCode::Esc => {
                    self.input = None;
                    if !self.server_search {
                        self.table.select(self.search_selection);
                        self.clamp_selection();
                    }
                }
                KeyCode::Enter => {
                    let query = input.trim().to_owned();
                    self.input = None;
                    if self.server_search && !query.is_empty() {
                        self.navigate(View::Search(query));
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                    self.find_in_view();
                }
                KeyCode::Char(c) => {
                    input.push(c);
                    self.find_in_view();
                }
                _ => {}
            }
            return;
        }
        if self.help {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') => self.help = false,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1)
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::PageDown => self.help_scroll = self.help_scroll.saturating_add(10),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => {
                self.help = true;
                self.help_scroll = 0;
            }
            KeyCode::Char('/') => {
                self.server_search = false;
                self.search_selection = self.table.selected();
                self.input = Some(String::new());
                self.sidebar = false;
            }
            KeyCode::Tab => {
                self.visual_anchor = None;
                self.sidebar = !self.sidebar;
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.visual_anchor = None;
                if self.sidebar {
                    self.back();
                } else {
                    self.sidebar = true;
                }
            }
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => self.open(),
            KeyCode::Char('v') if key.modifiers.is_empty() && key.kind == KeyEventKind::Press => {
                if self.visual_anchor.take().is_none()
                    && !self.sidebar
                    && self.selected_song().is_some()
                {
                    self.visual_anchor = self.table.selected();
                }
            }
            KeyCode::Esc | KeyCode::Backspace if self.visual_anchor.is_some() => {
                self.visual_anchor = None;
            }
            KeyCode::Esc | KeyCode::Backspace => self.back(),
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_selection(10)
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_selection(-10)
            }
            KeyCode::Char('G') => {
                if self.sidebar {
                    self.nav = NAV.len() - 1;
                } else {
                    self.table.select(Some(self.items.len().saturating_sub(1)));
                }
            }
            KeyCode::Char('g') => {
                if self
                    .last_g
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(600))
                {
                    if self.sidebar {
                        self.nav = 0;
                    } else {
                        self.table.select(Some(0));
                    }
                    self.last_g = None;
                } else {
                    self.last_g = Some(Instant::now());
                }
            }
            KeyCode::Char(c @ '0'..='9') => {
                self.nav = (c as u8 - b'0') as usize;
                self.select_nav();
            }
            KeyCode::Char(' ') => {
                if self.current.is_some() {
                    self.paused = !self.paused;
                    self.command(json!(["set_property", "pause", self.paused]));
                } else if !self.queue.is_empty() {
                    self.play(0);
                }
            }
            KeyCode::Char('L') => self.next(1),
            KeyCode::Char('H') => self.next(-1),
            KeyCode::Char(']') | KeyCode::Char('[') => {
                let amount = if key.code == KeyCode::Char(']') {
                    10.
                } else {
                    -10.
                };
                self.position = (self.position + amount).clamp(0., self.duration.max(0.));
                self.command(json!(["seek", amount, "relative"]));
            }
            KeyCode::Char('=') | KeyCode::Char('-') => {
                self.volume = self
                    .volume
                    .saturating_add_signed(if key.code == KeyCode::Char('=') {
                        5
                    } else {
                        -5
                    })
                    .min(100);
                self.command(json!(["set_property", "volume", self.volume]));
                self.save();
            }
            KeyCode::Char('m') => self.toggle_library_only(),
            KeyCode::Char('i') => {
                if let Some(song) = self.selected_song() {
                    if let Some(id) = song.artist_id.filter(|id| !id.trim().is_empty()) {
                        self.navigate(View::Artist(id));
                    } else if !song.artist.trim().is_empty() {
                        self.navigate(View::ArtistByName(song.artist.trim().into()));
                    } else {
                        self.status = "No artist information is available for this song.".into();
                    }
                } else {
                    self.status = "Select a song to open its artist.".into();
                }
            }
            KeyCode::Char('a') => self.open_playlist_dialog(),
            KeyCode::Char('e') => {
                let songs = self.take_action_songs();
                let count = songs.len();
                if count > 0 {
                    self.queue.extend(songs);
                    self.refresh_queue();
                    self.save();
                    self.status = if count == 1 {
                        "Added to queue".into()
                    } else {
                        format!("Added {count} songs to queue")
                    };
                }
            }
            KeyCode::Char('A') => {
                self.visual_anchor = None;
                self.queue.extend(self.items.iter().filter_map(|i| {
                    if let Item::Song(s) = i
                        && (!self.library_only || !s.is_external)
                    {
                        Some(s.clone())
                    } else {
                        None
                    }
                }));
                self.refresh_queue();
                self.save();
                self.status = "Added visible tracks to queue".into();
            }
            KeyCode::Char('x') if matches!(self.view, View::Queue) => self.remove_queue_songs(),
            KeyCode::Char('J') | KeyCode::Char('K') if matches!(self.view, View::Queue) => {
                let i = self.table.selected().unwrap_or(0);
                let j = i.saturating_add_signed(if key.code == KeyCode::Char('J') {
                    1
                } else {
                    -1
                });
                if i < self.queue.len() && j < self.queue.len() {
                    self.sync_play_tokens();
                    self.queue_play_tokens.swap(i, j);
                    self.queue.swap(i, j);
                    if self.current == Some(i) {
                        self.current = Some(j);
                    } else if self.current == Some(j) {
                        self.current = Some(i);
                    }
                    self.refresh_queue();
                    self.table.select(Some(j));
                    self.save();
                }
            }
            KeyCode::Char(c @ ('f' | '+' | 'd')) => self.update_stars(c),
            KeyCode::Char('r') => {
                if let Some(song) = self.selected_song() {
                    self.navigate(View::Radio(song.id));
                }
            }
            KeyCode::Char('R') => self.load(),
            KeyCode::Char('t') => {
                self.theme = self.theme.next();
                self.save();
                self.status = format!("Theme: {} · t cycles themes", self.theme.name());
            }
            KeyCode::Char('s') => {
                use rand::seq::SliceRandom;
                self.sync_play_tokens();
                let start = self.current.map_or(0, |current| current + 1);
                let mut entries: Vec<_> = self
                    .queue
                    .drain(start..)
                    .zip(self.queue_play_tokens.drain(start..))
                    .collect();
                entries.shuffle(&mut rand::thread_rng());
                for (song, token) in entries {
                    self.queue.push(song);
                    self.queue_play_tokens.push(token);
                }
                self.refresh_queue();
                self.save();
                self.status = "Shuffled upcoming queue".into();
            }
            KeyCode::Char('z') => {
                self.repeat = !self.repeat;
            }
            KeyCode::Char('o') => {
                if let View::Albums { kind, offset } = &mut self.view {
                    let kinds = [
                        "newest",
                        "alphabeticalByName",
                        "alphabeticalByArtist",
                        "frequent",
                        "recent",
                        "random",
                    ];
                    let index = kinds.iter().position(|k| k == kind).unwrap_or(0);
                    *kind = kinds[(index + 1) % kinds.len()].into();
                    *offset = 0;
                    self.load();
                }
            }
            KeyCode::Char('>') | KeyCode::Char('<') => {
                let forward = key.code == KeyCode::Char('>');
                match &mut self.view {
                    View::Albums { offset, .. } | View::Songs { offset } => {
                        *offset = if forward {
                            offset.saturating_add(100)
                        } else {
                            offset.saturating_sub(100)
                        };
                        self.load();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(app: &mut App, c: char) {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    #[test]
    fn visual_download_skips_library_tracks_and_duplicate_requests() {
        let mut app = App::for_tests();
        let songs = crate::test_support::songs();
        app.view = View::Discover;
        app.items = [3, 4, 4, 5, 6, 7]
            .map(|i| Item::Song(songs[i].clone()))
            .into();
        app.downloads
            .insert(songs[6].id.clone(), Download::requesting());
        let (tx, jobs) = mpsc::channel();
        app.tx = tx;

        for c in "vjjjjd".chars() {
            key(&mut app, c);
        }

        let requested: Vec<_> = jobs
            .try_iter()
            .map(|job| match job {
                Job::Star(song, true) => song.id,
                _ => panic!("Expected a download request"),
            })
            .collect();
        assert_eq!(requested, ["track-4", "track-5"]);
        assert!(app.visual_range().is_none());
    }

    #[test]
    fn visual_queue_actions_follow_row_order_and_keep_active_entry() {
        let mut app = App::for_tests();
        app.navigate(View::Discover);
        app.items = crate::test_support::songs()
            .into_iter()
            .map(Item::Song)
            .collect();
        app.table.select(Some(5));
        for c in "vkke8".chars() {
            key(&mut app, c);
        }
        let ids = |app: &App| {
            app.queue
                .iter()
                .map(|song| song.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&app), ["track-3", "track-4", "track-5"]);

        app.play(0);
        key(&mut app, 'v');
        app.play(2);
        assert_eq!(app.table.selected(), Some(0));
        key(&mut app, 'j');
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.view, View::Queue));
        assert!(app.visual_range().is_none());
        let active_token = app.queue_play_tokens[2].clone();
        for c in "vkx".chars() {
            key(&mut app, c);
        }
        assert_eq!(ids(&app), ["track-5"]);
        assert_eq!(app.current, Some(0));
        assert_eq!(app.queue_play_tokens, [active_token]);
    }

    #[test]
    fn visual_playlist_waits_for_all_indexed_tracks_and_submits_once_in_order() {
        let mut app = App::for_tests();
        let songs = crate::test_support::songs();
        app.view = View::Discover;
        app.items = songs[3..6].iter().cloned().map(Item::Song).collect();
        for song in &songs[4..6] {
            let mut download = Download::requesting();
            download.phase = Phase::Done;
            download.resolve_pending = true;
            app.downloads.insert(song.id.clone(), download);
        }
        app.next_acquisition_poll = Instant::now() + Duration::from_secs(60);
        let (tx, jobs) = mpsc::channel();
        app.tx = tx;
        let (replies, rx) = mpsc::channel();
        app.rx = rx;
        for c in "vjjanEvening".chars() {
            key(&mut app, c);
        }
        assert!(matches!(jobs.try_recv(), Ok(Job::PlaylistChoices(_))));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        app.key(enter);
        let indexed = |id: &str| Song {
            id: id.into(),
            ..Default::default()
        };
        app.install_library_copy("track-5".into(), indexed("local-5"));
        assert!(jobs.try_recv().is_err());
        app.install_library_copy("track-4".into(), indexed("local-4"));
        let Ok(Job::PlaylistAdd(id, target, ids)) = jobs.try_recv() else {
            panic!("Expected one playlist write");
        };
        assert_eq!(target.name(), "Evening");
        assert_eq!(ids, ["track-3", "local-4", "local-5"]);
        replies
            .send(Reply::PlaylistAdded(
                id,
                target,
                Err(PlaylistWriteIncomplete("Server skipped one song".into()).into()),
            ))
            .unwrap();
        app.tick();
        app.key(enter);
        assert!(jobs.try_recv().is_err());
        assert_eq!(
            app.playlist_dialog.as_ref().unwrap().error.as_deref(),
            Some("Server skipped one song")
        );
    }
    #[test]
    fn play_tokens_follow_queue_entries_and_survive_replay_and_reorder() {
        let mut app = App::for_tests();
        app.queue = crate::test_support::songs();
        app.sync_play_tokens();
        let playback = crate::test_support::TestPlayback::default();
        let commands = playback.commands.clone();
        app.player = Some(Box::new(playback));
        let tokens = app.queue_play_tokens.clone();
        assert_ne!(tokens[0], tokens[1]);
        app.play(0);
        app.play(0);
        assert_eq!(app.queue_play_tokens, tokens);
        let commands = commands.lock().unwrap();
        let loads: Vec<_> = commands.iter().filter(|c| c[0] == "loadfile").collect();
        assert_eq!(loads.len(), 2);
        for load in loads {
            let url = reqwest::Url::parse(load[1].as_str().unwrap()).unwrap();
            assert!(url.query_pairs().any(|(k, v)| k == "format" && v == "raw"));
            assert!(
                url.query_pairs()
                    .any(|(k, v)| k == "octoPlay" && v == tokens[0])
            );
        }
        drop(commands);
        app.view = View::Queue;
        app.refresh_queue();
        app.table.select(Some(0));
        key(&mut app, 'J');
        assert_eq!(app.queue_play_tokens[1], tokens[0]);
        app.table.select(Some(0));
        key(&mut app, 'x');
        assert_eq!(app.queue_play_tokens[0], tokens[0]);
        key(&mut app, 's');
        assert_eq!(app.queue.len(), app.queue_play_tokens.len());
        for token in &app.queue_play_tokens {
            assert!(tokens.contains(token));
        }
    }

    #[test]
    fn artwork_follows_playback_independently_of_cursor_and_view() {
        let mut app = App::for_tests();
        app.artwork.enabled = true;
        app.queue = crate::test_support::songs();
        app.items = app.queue.iter().cloned().map(Item::Song).collect();
        app.table.select(Some(2));
        app.tick();
        assert!(app.artwork.title.is_empty());

        app.play(0);
        app.tick();
        assert_eq!(app.artwork.title, "Track 0");
        key(&mut app, 'j');
        app.tick();
        assert_eq!(app.artwork.title, "Track 0");
        app.sidebar = true;
        app.tick();
        assert_eq!(app.artwork.title, "Track 0");
        app.view = View::Albums {
            kind: "newest".into(),
            offset: 0,
        };
        app.items = vec![Item::Album {
            id: "other".into(),
            name: "Other album".into(),
            artist: "Artist".into(),
            cover_art: Some("other-cover".into()),
        }];
        app.table.select(Some(0));
        app.sidebar = false;
        app.paused = true;
        app.tick();
        assert_eq!(app.artwork.title, "Track 0");

        app.play(1);
        app.tick();
        assert_eq!(app.artwork.title, "Track 1");
        app.current = None;
        app.tick();
        assert!(app.artwork.title.is_empty());
        assert!(app.artwork.protocol.is_none());
    }

    #[test]
    fn artist_shortcut_uses_song_id_or_name_and_preserves_playback_and_back_navigation() {
        let mut app = App::for_tests();
        let song: Song = serde_json::from_value(
            json!({"id":"song","title":"Selected","artist":"Artist","artistId":"artist-id"}),
        )
        .unwrap();
        app.queue = crate::test_support::songs();
        app.current = Some(1);
        app.view = View::Search("Selected".into());
        app.items = vec![Item::Song(song)];
        app.table.select(Some(0));
        key(&mut app, 'i');
        assert!(matches!(&app.view, View::Artist(id) if id == "artist-id"));
        assert_eq!(app.current, Some(1));
        assert_eq!(app.queue.len(), 8);
        app.back();
        assert!(matches!(&app.view, View::Search(query) if query == "Selected"));
        assert_eq!(app.selected_song().unwrap().id, "song");
        if let Item::Song(song) = &mut app.items[0] {
            song.artist_id = None;
        }
        key(&mut app, 'i');
        assert!(matches!(&app.view, View::ArtistByName(name) if name == "Artist"));
        app.back();
        if let Item::Song(song) = &mut app.items[0] {
            song.artist.clear();
        }
        key(&mut app, 'i');
        assert!(app.status.contains("No artist information"));
        assert!(matches!(app.view, View::Search(_)));
        app.items.clear();
        key(&mut app, 'i');
        assert!(app.status.contains("Select a song"));
    }

    #[test]
    fn library_mode_filters_all_server_views_after_resolving_downloaded_copies() {
        let views = [
            View::Search("test".into()),
            View::Songs { offset: 0 },
            View::Album("album".into()),
            View::Artist("artist".into()),
            View::ArtistByName("Artist".into()),
            View::Playlist("playlist".into()),
            View::Discover,
            View::Radio("seed".into()),
            View::Station("station".into()),
            View::Genre("Rock".into()),
        ];
        for view in views {
            let mut app = App::for_tests();
            app.library_only = true;
            let songs = crate::test_support::songs();
            app.library_copies
                .insert(songs[4].id.clone(), songs[1].clone());
            let (tx, rx) = mpsc::channel();
            app.rx = rx;
            app.navigate(view);
            tx.send(Reply::Loaded(
                app.generation,
                Ok(vec![
                    Item::Song(songs[0].clone()),
                    Item::Song(songs[4].clone()),
                    Item::Song(songs[5].clone()),
                    Item::Artist {
                        id: "artist".into(),
                        name: "Artist".into(),
                    },
                ]),
            ))
            .unwrap();
            app.tick();
            assert_eq!(app.items.len(), 3);
            assert!(matches!(&app.items[0],Item::Song(song) if song.id == songs[0].id));
            assert!(matches!(&app.items[1],Item::Song(song) if song.id == songs[1].id));
            assert!(matches!(&app.items[2], Item::Artist { .. }));
        }
    }

    #[test]
    fn enabling_library_mode_preserves_local_playback_and_stops_external_playback() {
        for current in [0, 3] {
            let mut app = App::for_tests();
            let songs = crate::test_support::songs();
            app.queue = vec![
                songs[4].clone(),
                songs[0].clone(),
                songs[5].clone(),
                songs[1].clone(),
            ];
            let playback = crate::test_support::TestPlayback::default();
            let commands = playback.commands.clone();
            app.player = Some(Box::new(playback));
            app.play(current);
            let tokens = app.queue_play_tokens.clone();
            commands.lock().unwrap().clear();
            key(&mut app, 'm');
            assert!(app.library_only);
            assert_eq!(
                app.queue
                    .iter()
                    .map(|song| song.id.as_str())
                    .collect::<Vec<_>>(),
                ["track-0", "track-1"]
            );
            assert_eq!(
                app.queue_play_tokens,
                vec![tokens[1].clone(), tokens[3].clone()]
            );
            if current == 3 {
                assert_eq!(app.current, Some(1));
                assert!(commands.lock().unwrap().is_empty());
            } else {
                assert_eq!(app.current, None);
                assert!(app.pending_history.is_none());
                assert_eq!(*commands.lock().unwrap(), vec![json!(["stop"])]);
            }
            commands.lock().unwrap().clear();
            app.queue.push(songs[4].clone());
            app.play(2);
            assert!(commands.lock().unwrap().is_empty());
            assert!(app.status.contains("external playback is disabled"));
        }
    }

    #[test]
    fn library_mode_filters_cached_history_and_ignores_results_from_before_toggle() {
        let mut app = App::for_tests();
        let songs = crate::test_support::songs();
        app.listening_history = songs.clone();
        app.view = View::Search("test".into());
        app.items = songs.iter().cloned().map(Item::Song).collect();
        app.table.select(Some(7));
        app.navigate(View::Home);
        key(&mut app, 'm');
        app.back();
        assert_eq!(app.items.len(), 4);
        assert_eq!(app.table.selected(), Some(3));
        key(&mut app, '9');
        assert_eq!(app.items.len(), 4);
        assert_eq!(app.listening_history.len(), 8);
        app.table.select(Some(2));
        app.refresh_listening_history();
        assert_eq!(app.selected_song().unwrap().id, "track-2");
        key(&mut app, 'm');
        assert_eq!(app.items.len(), 8);

        let (tx, rx) = mpsc::channel();
        app.rx = rx;
        app.navigate(View::Search("test".into()));
        let old = app.generation;
        key(&mut app, 'm');
        tx.send(Reply::Loaded(
            old,
            Ok(songs.iter().cloned().map(Item::Song).collect()),
        ))
        .unwrap();
        app.tick();
        assert!(app.items.is_empty());
        assert!(app.loading);
        tx.send(Reply::Loaded(
            app.generation,
            Ok(songs.into_iter().map(Item::Song).collect()),
        ))
        .unwrap();
        app.tick();
        assert_eq!(app.items.len(), 4);
    }

    #[test]
    fn backing_into_library_only_cache_after_disabling_mode_fetches_online_results_again() {
        let mut app = App::for_tests();
        app.library_only = true;
        app.view = View::Search("artist".into());
        app.items = vec![Item::Song(crate::test_support::songs()[0].clone())];
        app.navigate(View::Home);
        key(&mut app, 'm');
        let (tx, rx) = mpsc::channel();
        app.tx = tx;
        app.back();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Job::Load(_, View::Search(_), false)
        ));
        assert!(app.loading);
    }

    #[test]
    fn library_mode_is_saved_and_restored_per_session_without_losing_history() {
        let mut app = App::for_tests();
        let directory =
            std::env::temp_dir().join(format!("octo-mode-test-{:x}", rand::random::<u64>()));
        let path = directory.join("session.json");
        app.session_path = Some(path.clone());
        app.queue = crate::test_support::songs();
        app.listening_history = crate::test_support::songs();
        key(&mut app, 'm');
        let (tx, _) = mpsc::channel();
        let (_, rx) = mpsc::channel();
        let mut restored = App::with_channels(app.api.clone(), 70, Some(path), tx, rx);
        assert!(restored.library_only);
        assert_eq!(restored.queue.len(), 4);
        assert_eq!(restored.listening_history.len(), 8);
        assert!(restored.current.is_none());
        key(&mut restored, '9');
        assert_eq!(restored.items.len(), 4);
        key(&mut restored, 'm');
        assert_eq!(restored.items.len(), 8);
        std::fs::remove_dir_all(directory).unwrap();
        let old: Session = serde_json::from_value(json!({"queue":[],"volume":70})).unwrap();
        assert!(!old.library_only);
    }

    #[test]
    fn home_opens_offline_and_keeps_number_shortcuts() {
        let mut app = App::for_tests();
        assert!(matches!(app.view, View::Home));
        assert!(!app.loading);
        assert_eq!(app.items[0].title(), "Recently played");
        // Returning Home is local even if a previous server request is outstanding.
        key(&mut app, '3');
        assert!(matches!(app.view, View::Songs { .. }));
        key(&mut app, '0');
        assert!(matches!(app.view, View::Home));
        assert!(!app.loading);
        key(&mut app, '2');
        assert!(matches!(app.view, View::Artists));
        key(&mut app, '1');
        assert_eq!(app.input.as_deref(), Some(""));
        assert!(app.server_search);
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        for c in '1'..='9' {
            key(&mut app, c);
            assert_eq!(app.nav, c.to_digit(10).unwrap() as usize);
            if app.input.is_some() {
                app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
        }
        assert!(matches!(app.view, View::History));
    }
    #[test]
    fn home_album_shelves_support_paging_and_back() {
        let mut app = App::for_tests();
        for (index, kind) in [
            (0, "recent"),
            (1, "newest"),
            (2, "frequent"),
            (3, "random"),
            (4, "highest"),
        ] {
            key(&mut app, '0');
            app.table.select(Some(index));
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(matches!(&app.view,View::Albums {kind:k,offset:0} if k==kind));
            key(&mut app, '>');
            assert!(matches!(&app.view,View::Albums {kind:k,offset:100} if k==kind));
            app.back();
            assert!(matches!(app.view, View::Home));
            assert_eq!(app.table.selected(), Some(index));
        }
        app.table.select(Some(6));
        app.open();
        assert!(matches!(app.view, View::Discover));
    }
    #[test]
    fn browse_play_and_remove_current_queue_item() {
        let mut app = App::for_tests();
        app.table.select(Some(1));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.items = vec![Item::Album {
            id: "album-1".into(),
            name: "Test album".into(),
            artist: "Test artist".into(),
            cover_art: None,
        }];
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.view, View::Album(_)));
        app.items = vec![Item::Song(crate::test_support::songs().remove(0))];
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current, Some(0));
        key(&mut app, '8');
        key(&mut app, 'x');
        assert!(app.queue.is_empty());
        assert_eq!(app.current, None);
        key(&mut app, 'j');
        assert_eq!(app.table.selected(), Some(0));
    }
    #[test]
    fn queue_reordering_preserves_current_song() {
        let mut app = App::for_tests();
        key(&mut app, '3');
        app.items = crate::test_support::songs()
            .into_iter()
            .map(Item::Song)
            .collect();
        key(&mut app, 'A');
        key(&mut app, '8');
        app.play(1);
        let id = app.queue[1].id.clone();
        app.table.select(Some(1));
        key(&mut app, 'J');
        assert_eq!(app.current, Some(2));
        assert_eq!(app.queue[2].id, id);
        key(&mut app, 's');
        assert_eq!(app.queue[2].id, id);
    }
    #[test]
    fn old_navigation_response_cannot_replace_new_view() {
        let mut app = App::for_tests();
        let (tx, rx) = mpsc::channel();
        app.rx = rx;
        let stale = app.generation;
        key(&mut app, '6');
        tx.send(Reply::Loaded(
            app.generation,
            Ok(crate::test_support::songs()
                .into_iter()
                .map(Item::Song)
                .collect()),
        ))
        .unwrap();
        tx.send(Reply::Loaded(stale, Ok(vec![]))).unwrap();
        app.tick();
        assert!(!app.items.is_empty());
        assert!(matches!(app.view, View::Discover));
        tx.send(Reply::Loaded(
            app.generation,
            Err(anyhow::anyhow!("Offline")),
        ))
        .unwrap();
        app.tick();
        assert_eq!(app.status, "Offline");
        assert!(!app.loading);
    }
    #[test]
    fn shifted_vim_keys_change_tracks_without_changing_browse_selection() {
        let mut app = App::for_tests();
        key(&mut app, '3');
        app.items = crate::test_support::songs()
            .into_iter()
            .map(Item::Song)
            .collect();
        key(&mut app, 'A');
        app.play(1);
        let selection = app.table.selected();
        app.key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT));
        assert_eq!(app.current, Some(2));
        app.key(KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT));
        assert_eq!(app.current, Some(1));
        assert_eq!(app.table.selected(), selection);
        key(&mut app, 'n');
        key(&mut app, 'p');
        assert_eq!(app.current, Some(1));
    }
    #[test]
    fn queue_cursor_follows_playback_until_user_browses_elsewhere() {
        let mut app = App::for_tests();
        app.queue = crate::test_support::songs();
        app.play(4);
        key(&mut app, '8');
        assert_eq!(app.table.selected(), Some(4));
        key(&mut app, 'L');
        assert_eq!(app.table.selected(), Some(5));
        key(&mut app, 'k');
        key(&mut app, 'L');
        assert_eq!(app.current, Some(6));
        assert_eq!(app.table.selected(), Some(4));
    }
    #[test]
    fn repeat_and_end_of_queue_are_explicit() {
        let mut app = App::for_tests();
        key(&mut app, '3');
        app.items = crate::test_support::songs()
            .into_iter()
            .map(Item::Song)
            .collect();
        key(&mut app, 'A');
        app.play(app.queue.len() - 1);
        app.next(1);
        assert!(app.current.is_none());
        app.repeat = true;
        app.play(app.queue.len() - 1);
        app.next(1);
        assert_eq!(app.current, Some(0));
        key(&mut app, ' ');
        assert!(app.paused);
    }
    #[test]
    fn download_shortcut_requests_external_song_only() {
        let mut app = App::for_tests();
        let (tx, rx) = mpsc::channel();
        app.tx = tx;
        // Use local view data so this test never connects to a server.
        app.items = crate::test_support::songs()
            .into_iter()
            .map(Item::Song)
            .collect();
        app.table.select(Some(0));
        key(&mut app, 'd');
        assert_eq!(app.status, "Already in library");
        assert!(rx.try_recv().is_err());
        app.table.select(Some(4));
        key(&mut app, 'd');
        match rx.try_recv().unwrap() {
            Job::Star(song, true) => assert_eq!(song.id, "track-4"),
            _ => panic!("Expected acquisition request"),
        }
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn download_request_progress_completion_and_duplicate_keys() {
        let mut app = App::for_tests();
        let (jobs_tx, jobs_rx) = mpsc::channel();
        app.tx = jobs_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        let song = crate::test_support::songs().remove(4);
        app.items = vec![Item::Song(song.clone())];
        key(&mut app, 'd');
        assert_eq!(app.downloads[&song.id].phase, Phase::Requesting);
        assert!(matches!(jobs_rx.try_recv().unwrap(), Job::Star(_, true)));
        key(&mut app, '+');
        assert!(jobs_rx.try_recv().is_err());
        reply_tx
            .send(Reply::Starred(Box::new(song.clone()), true, Ok(())))
            .unwrap();
        app.tick();
        assert_eq!(app.downloads[&song.id].phase, Phase::Requested);
        assert!(matches!(jobs_rx.try_recv().unwrap(), Job::Acquisitions));
        reply_tx
            .send(Reply::Acquisitions(Ok(Some(vec![Acquisition {
                id: song.id.clone(),
                state: "downloading".into(),
                progress: Some(0.42),
                source: Some("Soulseek".into()),
                ..Default::default()
            }]))))
            .unwrap();
        app.tick();
        assert_eq!(app.downloads[&song.id].label(), "↓ 42%");
        app.queue = vec![song.clone()];
        key(&mut app, '8');
        assert!(app.downloads[&song.id].detail().contains("Soulseek"));
        reply_tx
            .send(Reply::Acquisitions(Ok(Some(vec![Acquisition {
                id: song.id.clone(),
                state: "done".into(),
                ..Default::default()
            }]))))
            .unwrap();
        app.tick();
        assert_eq!(app.downloads[&song.id].phase, Phase::Done);
        assert!(matches!(
            jobs_rx.try_recv().unwrap(),
            Job::ResolveLibrary(_, _)
        ));
        reply_tx
            .send(Reply::LibraryResolved(
                song.id.clone(),
                Ok(Some(Box::new(Song {
                    id: "library-track".into(),
                    title: song.title.clone(),
                    ..Default::default()
                }))),
            ))
            .unwrap();
        app.tick();
        key(&mut app, 'd');
        assert!(jobs_rx.try_recv().is_err());
    }
    #[test]
    fn download_failures_can_retry_and_unsupported_status_stays_requested() {
        let mut app = App::for_tests();
        let song = crate::test_support::songs().remove(4);
        let (jobs_tx, jobs_rx) = mpsc::channel();
        app.tx = jobs_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        app.items = vec![Item::Song(song.clone())];
        key(&mut app, '+');
        let _ = jobs_rx.recv().unwrap();
        reply_tx
            .send(Reply::Starred(
                Box::new(song.clone()),
                true,
                Err(anyhow::anyhow!("Rejected")),
            ))
            .unwrap();
        app.tick();
        assert_eq!(app.downloads[&song.id].phase, Phase::Failed);
        key(&mut app, 'd');
        assert!(matches!(jobs_rx.try_recv().unwrap(), Job::Star(_, true)));
        reply_tx
            .send(Reply::Starred(Box::new(song.clone()), true, Ok(())))
            .unwrap();
        app.tick();
        let _ = jobs_rx.recv().unwrap();
        reply_tx.send(Reply::Acquisitions(Ok(None))).unwrap();
        app.tick();
        assert_eq!(app.downloads[&song.id].phase, Phase::Requested);
        assert!(
            app.downloads[&song.id]
                .detail()
                .contains("server status unavailable")
        );
        assert!(!app.downloads[&song.id].pollable());
    }
    #[test]
    fn library_copy_updates_queue_duplicates_history_and_late_results_without_restarting_audio() {
        let mut app = App::for_tests();
        let remote = crate::test_support::songs().remove(4);
        let directory =
            std::env::temp_dir().join(format!("octo-queue-test-{:x}", rand::random::<u64>()));
        app.session_path = Some(directory.join("session.json"));
        app.listening_history = vec![remote.clone()];
        app.queue = vec![remote.clone(), remote.clone()];
        app.current = Some(0);
        app.position = 12.;
        app.view = View::Queue;
        app.items = app.queue.iter().cloned().map(Item::Song).collect();
        app.back_stack.push((
            View::Songs { offset: 0 },
            vec![Item::Song(remote.clone())],
            0,
            false,
        ));
        let commands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        app.player = Some(Box::new(crate::test_support::TestPlayback {
            commands: commands.clone(),
            ..Default::default()
        }));
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        reply_tx
            .send(Reply::Acquisitions(Ok(Some(vec![Acquisition {
                id: remote.id.clone(),
                state: "done".into(),
                library_id: Some("library-42".into()),
                ..Default::default()
            }]))))
            .unwrap();
        app.tick();
        assert!(
            matches!(job_rx.try_recv().unwrap(),Job::ResolveLibrary(source,id) if source==remote.id && id=="library-42")
        );
        assert!(app.queue[0].is_external);
        reply_tx
            .send(Reply::LibraryResolved(remote.id.clone(), Ok(None)))
            .unwrap();
        app.tick();
        assert!(app.queue[0].is_external);
        assert!(!app.downloads[&remote.id].library_resolved);
        let library = Song {
            id: "library-42".into(),
            title: remote.title.clone(),
            album: "Local album".into(),
            ..Default::default()
        };
        reply_tx
            .send(Reply::LibraryResolved(
                remote.id.clone(),
                Ok(Some(Box::new(library))),
            ))
            .unwrap();
        app.tick();
        assert!(
            app.queue
                .iter()
                .all(|s| s.id == "library-42" && !s.is_external)
        );
        assert_eq!(app.items[0].playback_source(), "Library");
        assert_eq!(app.back_stack[0].1[0].playback_source(), "Library");
        assert_eq!(app.listening_history[0].id, "library-42");
        assert!(!app.listening_history[0].is_external);
        assert_eq!(app.current, Some(0));
        assert_eq!(app.position, 12.);
        assert!(commands.lock().unwrap().is_empty());
        reply_tx
            .send(Reply::Loaded(app.generation, Ok(vec![Item::Song(remote)])))
            .unwrap();
        app.tick();
        assert_eq!(app.items[0].playback_source(), "Library");
        let saved: Session =
            serde_json::from_slice(&std::fs::read(directory.join("session.json")).unwrap())
                .unwrap();
        assert!(
            saved
                .queue
                .iter()
                .all(|song| song.id == "library-42" && !song.is_external)
        );
        std::fs::remove_dir_all(directory).unwrap();
        app.play(1);
        let messages = commands.lock().unwrap();
        let url = reqwest::Url::parse(messages[0][1].as_str().unwrap()).unwrap();
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "id" && value == "library-42")
        );
    }
    #[test]
    fn playlist_submission_waits_for_indexing_and_sends_library_id_only() {
        let mut app = App::for_tests();
        let remote = crate::test_support::songs().remove(4);
        app.items = vec![Item::Song(remote.clone())];
        app.queue = vec![remote.clone()];
        let mut download = Download::requesting();
        download.update(&Acquisition {
            state: "done".into(),
            library_id: Some("local-song".into()),
            ..Default::default()
        });
        app.downloads.insert(remote.id.clone(), download);
        app.next_acquisition_poll = Instant::now() + Duration::from_secs(60);
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        key(&mut app, 'a');
        let Job::PlaylistChoices(dialog_id) = job_rx.recv().unwrap() else {
            unreachable!()
        };
        reply_tx
            .send(Reply::PlaylistChoices(
                dialog_id,
                Ok(vec![PlaylistChoice {
                    id: "playlist".into(),
                    name: "Evening".into(),
                    ..Default::default()
                }]),
            ))
            .unwrap();
        app.tick();
        assert!(matches!(job_rx.recv().unwrap(),Job::ResolveLibrary(_,id) if id=="local-song"));
        key(&mut app, 'j');
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.playlist_dialog
                .as_ref()
                .unwrap()
                .pending_target
                .is_some()
        );
        assert!(job_rx.try_recv().is_err());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(job_rx.try_recv().is_err());
        reply_tx
            .send(Reply::LibraryResolved(
                remote.id.clone(),
                Ok(Some(Box::new(Song {
                    id: "local-song".into(),
                    title: remote.title,
                    ..Default::default()
                }))),
            ))
            .unwrap();
        app.tick();
        assert!(
            matches!(job_rx.recv().unwrap(),Job::PlaylistAdd(id,_,song) if id==dialog_id && song==["local-song"])
        );
        assert_eq!(app.queue[0].id, "local-song");
        assert!(!app.queue[0].is_external);
    }
    #[test]
    fn cancelling_index_wait_never_submits_the_playlist_change() {
        let mut app = App::for_tests();
        let remote = crate::test_support::songs().remove(4);
        app.items = vec![Item::Song(remote.clone())];
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        key(&mut app, 'a');
        let _ = job_rx.recv().unwrap();
        let mut download = Download::requesting();
        download.phase = Phase::Done;
        download.resolve_pending = true;
        app.downloads.insert(remote.id.clone(), download);
        key(&mut app, 'n');
        for c in "New list".chars() {
            key(&mut app, c);
        }
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.playlist_dialog
                .as_ref()
                .unwrap()
                .pending_target
                .is_some()
        );
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.playlist_dialog.is_none());
        reply_tx
            .send(Reply::LibraryResolved(
                remote.id,
                Ok(Some(Box::new(Song {
                    id: "local-song".into(),
                    ..Default::default()
                }))),
            ))
            .unwrap();
        app.tick();
        assert!(job_rx.try_recv().is_err());
    }
    #[test]
    fn readonly_playlist_stays_visible_but_normal_playlist_can_be_added_to() {
        let mut app = App::for_tests();
        app.items = vec![Item::Song(crate::test_support::songs().remove(0))];
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        key(&mut app, 'a');
        let Job::PlaylistChoices(id) = job_rx.recv().unwrap() else {
            unreachable!()
        };
        reply_tx
            .send(Reply::PlaylistChoices(
                id,
                Ok(vec![
                    PlaylistChoice {
                        id: "station".into(),
                        name: "Station".into(),
                        readonly: true,
                        ..Default::default()
                    },
                    PlaylistChoice {
                        id: "mine".into(),
                        name: "My playlist".into(),
                        readonly: false,
                        ..Default::default()
                    },
                ]),
            ))
            .unwrap();
        app.tick();
        assert_eq!(app.playlist_dialog.as_ref().unwrap().choices.len(), 2);
        key(&mut app, 'j');
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(job_rx.try_recv().is_err());
        assert!(
            app.playlist_dialog
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("read-only")
        );
        key(&mut app, 'j');
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(job_rx.recv().unwrap(),Job::PlaylistAdd(_,PlaylistTarget::Existing {id,..},_) if id=="mine")
        );
    }
    #[test]
    fn playlist_picker_appends_captured_song_and_preserves_queue() {
        let mut app = App::for_tests();
        app.view = View::Songs { offset: 0 };
        app.items = crate::test_support::songs()
            .into_iter()
            .map(Item::Song)
            .collect();
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        key(&mut app, 'a');
        assert!(app.queue.is_empty());
        let Job::PlaylistChoices(id) = job_rx.try_recv().unwrap() else {
            panic!("Expected playlist list request")
        };
        reply_tx
            .send(Reply::PlaylistChoices(
                id,
                Ok(vec![PlaylistChoice {
                    id: "list-1".into(),
                    name: "Evening".into(),
                    readonly: false,
                    ..Default::default()
                }]),
            ))
            .unwrap();
        app.tick();
        key(&mut app, 'j');
        assert_eq!(app.table.selected(), Some(0));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Job::PlaylistAdd(request, target, song) = job_rx.try_recv().unwrap() else {
            panic!("Expected playlist append")
        };
        assert_eq!(song, ["track-0"]);
        assert!(matches!(&target,PlaylistTarget::Existing {id,..} if id=="list-1"));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(job_rx.try_recv().is_err());
        reply_tx
            .send(Reply::PlaylistAdded(
                request,
                target.clone(),
                Err(anyhow::anyhow!("Permission denied")),
            ))
            .unwrap();
        app.tick();
        assert!(
            app.playlist_dialog
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("Permission denied")
        );
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            job_rx.try_recv().unwrap(),
            Job::PlaylistAdd(_, _, _)
        ));
        reply_tx
            .send(Reply::PlaylistAdded(request, target, Ok(())))
            .unwrap();
        app.tick();
        assert!(app.playlist_dialog.is_none());
        assert!(app.status.contains("Evening"));
        assert!(app.queue.is_empty());
        key(&mut app, 'e');
        assert_eq!(app.queue[0].id, "track-0");
    }
    #[test]
    fn new_playlist_name_is_text_input_and_blank_names_do_not_submit() {
        let mut app = App::for_tests();
        app.items = vec![Item::Song(crate::test_support::songs().remove(0))];
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        key(&mut app, 'a');
        let _ = job_rx.recv().unwrap();
        key(&mut app, 'n');
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(job_rx.try_recv().is_err());
        assert!(app.playlist_dialog.as_ref().unwrap().error.is_some());
        for c in "  Café j/k  ".chars() {
            key(&mut app, c);
        }
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Job::PlaylistAdd(id, target, song) = job_rx.try_recv().unwrap() else {
            panic!("Expected create with song")
        };
        assert!(matches!(&target,PlaylistTarget::New {name} if name=="Café j/k"));
        assert_eq!(song, ["track-0"]);
        reply_tx
            .send(Reply::PlaylistAdded(id, target, Ok(())))
            .unwrap();
        app.tick();
        assert!(app.playlist_dialog.is_none());
    }
    #[test]
    fn closing_picker_discards_late_list_results() {
        let mut app = App::for_tests();
        app.items = vec![Item::Song(crate::test_support::songs().remove(0))];
        let (job_tx, job_rx) = mpsc::channel();
        app.tx = job_tx;
        let (reply_tx, reply_rx) = mpsc::channel();
        app.rx = reply_rx;
        key(&mut app, 'a');
        let Job::PlaylistChoices(old) = job_rx.recv().unwrap() else {
            unreachable!()
        };
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.playlist_dialog.is_none());
        key(&mut app, 'a');
        let Job::PlaylistChoices(new) = job_rx.recv().unwrap() else {
            unreachable!()
        };
        assert_ne!(old, new);
        reply_tx
            .send(Reply::PlaylistChoices(
                old,
                Ok(vec![PlaylistChoice {
                    id: "old".into(),
                    ..Default::default()
                }]),
            ))
            .unwrap();
        app.tick();
        assert!(app.playlist_dialog.as_ref().unwrap().choices.is_empty());
        assert!(app.playlist_dialog.as_ref().unwrap().loading);
    }
    #[test]
    fn now_playing_reports_confirmed_library_tracks_once_per_start() {
        use PlayerEvent::{Error, Loaded, Paused, Position};

        let mut app = App::for_tests();
        let (reports, tracks) = mpsc::channel();
        app.now_playing = Some(reports);
        app.queue = crate::test_support::songs();
        app.queue[1].is_external = true;
        let player = crate::test_support::TestPlayback::default();
        let events = player.events.clone();
        app.player = Some(Box::new(player));
        let tick = |app: &mut App, playback_events: Vec<PlayerEvent>, expected: &[&str]| {
            events.lock().unwrap().extend(playback_events);
            app.tick();
            assert_eq!(tracks.try_iter().collect::<Vec<_>>(), expected);
        };

        app.play(0);
        tick(&mut app, vec![Position(1.)], &[]);
        tick(&mut app, vec![Loaded, Position(0.)], &[]);
        tick(&mut app, vec![Paused(true), Position(0.5)], &[]);
        tick(
            &mut app,
            vec![Paused(false), Position(1.), Position(2.)],
            &["track-0"],
        );

        app.play(1);
        tick(&mut app, vec![Loaded, Position(1.)], &[]);
        app.play(2);
        tick(
            &mut app,
            vec![Error("Stream failed".into()), Position(1.)],
            &[],
        );
        app.play(2);
        tick(&mut app, vec![Loaded, Position(1.)], &["track-2"]);
        app.play(0);
        tick(&mut app, vec![Loaded, Position(1.)], &["track-0"]);
    }
    #[test]
    fn now_playing_failure_is_visible_only_for_the_current_track() {
        let mut app = App::for_tests();
        let (replies, rx) = mpsc::channel();
        app.rx = rx;
        app.queue = crate::test_support::songs();
        app.play(1);
        let report_failure = |id: &str| {
            replies
                .send(Reply::NowPlayingFailed(
                    id.into(),
                    anyhow::anyhow!("scrobble: HTTP 503"),
                ))
                .unwrap();
        };

        report_failure("track-0");
        let status = app.status.clone();
        app.tick();
        assert_eq!(app.status, status);

        report_failure("track-1");
        app.tick();
        assert_eq!(app.status, "Now Playing report failed (scrobble: HTTP 503)");
        assert_eq!(app.current, Some(1));
    }
    #[test]
    fn listening_history_records_confirmed_playback_and_survives_restarts() {
        let mut app = App::for_tests();
        app.queue = crate::test_support::songs();
        let directory =
            std::env::temp_dir().join(format!("octo-listening-test-{:x}", rand::random::<u64>()));
        let path = directory.join("session.json");
        app.session_path = Some(path.clone());
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        app.player = Some(Box::new(crate::test_support::TestPlayback {
            events: events.clone(),
            ..Default::default()
        }));
        app.play(0);
        events.lock().unwrap().push(PlayerEvent::Position(1.));
        app.tick();
        assert!(app.listening_history.is_empty());
        events
            .lock()
            .unwrap()
            .extend([PlayerEvent::Loaded, PlayerEvent::Position(0.)]);
        app.tick();
        assert!(app.listening_history.is_empty());
        events.lock().unwrap().push(PlayerEvent::Position(0.5));
        app.tick();
        assert_eq!(app.listening_history[0].id, "track-0");
        app.play(1);
        events.lock().unwrap().extend([
            PlayerEvent::Error("Stream failed".into()),
            PlayerEvent::Position(1.),
        ]);
        app.tick();
        assert_eq!(app.listening_history.len(), 1);
        for index in [2, 0] {
            app.play(index);
            events
                .lock()
                .unwrap()
                .extend([PlayerEvent::Loaded, PlayerEvent::Position(1.)]);
            app.tick();
        }
        assert_eq!(
            app.listening_history
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["track-0", "track-2"]
        );
        let (tx, jobs) = mpsc::channel();
        let (_reply, rx) = mpsc::channel();
        let mut restored = App::with_channels(app.api.clone(), 70, Some(path), tx, rx);
        key(&mut restored, '9');
        assert!(matches!(restored.view, View::History));
        assert_eq!(restored.items[0].title(), "Track 0");
        restored.queue.clear();
        key(&mut restored, 'a');
        assert!(matches!(jobs.try_recv().unwrap(), Job::PlaylistChoices(_)));
        assert_eq!(
            restored.playlist_dialog.as_ref().unwrap().songs[0].id,
            "track-0"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn listening_history_is_bounded_and_keeps_selection_while_new_tracks_arrive() {
        let mut app = App::for_tests();
        app.listening_history = (0..1000)
            .map(|n| Song {
                id: n.to_string(),
                title: format!("Track {n}"),
                ..Default::default()
            })
            .collect();
        key(&mut app, '9');
        app.table.select(Some(10));
        app.record_play(Song {
            id: "new".into(),
            title: "New track".into(),
            ..Default::default()
        });
        assert_eq!(app.listening_history.len(), 1000);
        assert_eq!(app.items[0].title(), "New track");
        assert_eq!(app.selected_song().unwrap().id, "10");
        assert!(!app.listening_history.iter().any(|s| s.id == "999"));
        app.record_play(Song {
            id: "10".into(),
            title: "Track 10".into(),
            ..Default::default()
        });
        assert_eq!(app.listening_history[0].id, "10");
        assert_eq!(
            app.listening_history
                .iter()
                .filter(|s| s.id == "10")
                .count(),
            1
        );
        assert_eq!(app.table.selected(), Some(0));
    }
    #[test]
    fn theme_shortcut_and_old_sessions_remain_compatible() {
        let mut app = App::for_tests();
        key(&mut app, 't');
        assert_eq!(app.theme, Theme::Nord);
        let saved = serde_json::to_vec(&Session {
            library_only: false,
            theme: app.theme,
            volume: 70,
            queue: crate::test_support::songs(),
            listening_history: vec![],
        })
        .unwrap();
        let restored: Session = serde_json::from_slice(&saved).unwrap();
        assert_eq!(restored.theme, Theme::Nord);
        assert_eq!(
            restored.queue[4].octo_suggested_by.as_deref(),
            Some("Last.fm")
        );
        assert_eq!(
            serde_json::from_str::<Session>(r#"{"queue":[],"volume":70}"#)
                .unwrap()
                .theme,
            Theme::Spotifyish
        );
    }
    #[test]
    fn view_search_moves_to_first_match_without_filtering_or_server_jobs() {
        let mut app = App::for_tests();
        app.view = View::Queue;
        app.queue = vec![
            Song {
                id: "a".into(),
                title: "Opening".into(),
                artist: "Björk".into(),
                ..Default::default()
            },
            Song {
                id: "b".into(),
                title: "Café".into(),
                album: "Evening".into(),
                ..Default::default()
            },
            Song {
                id: "c".into(),
                title: "Café reprise".into(),
                ..Default::default()
            },
        ];
        app.refresh_queue();
        app.table.select(Some(2));
        let (tx, jobs) = mpsc::channel();
        app.tx = tx;
        key(&mut app, '/');
        for c in "CAFÉ".chars() {
            key(&mut app, c);
        }
        assert_eq!(app.table.selected(), Some(1));
        assert_eq!(app.items.len(), 3);
        assert!(matches!(app.view, View::Queue));
        assert!(jobs.try_recv().is_err());
        key(&mut app, '!');
        assert_eq!(app.table.selected(), Some(1));
        app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.input.as_deref(), Some("CAFÉ"));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.table.selected(), Some(2));

        for query in ["BJÖRK", "evening"] {
            key(&mut app, '/');
            for c in query.chars() {
                key(&mut app, c);
            }
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert_eq!(
                app.selected_song().unwrap().id,
                if query == "BJÖRK" { "a" } else { "b" }
            );
        }
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current, Some(1));
        assert_eq!(app.queue.len(), 3);
        assert!(jobs.try_recv().is_err());
    }

    #[test]
    fn unicode_search_and_history() {
        let mut app = App::for_tests();
        let (tx, jobs) = mpsc::channel();
        app.tx = tx;
        key(&mut app, '1');
        key(&mut app, 'é');
        app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.input, Some(String::new()));
        for c in "radiohead".chars() {
            key(&mut app, c);
        }
        assert!(jobs.try_recv().is_err());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(&app.view,View::Search(query) if query=="radiohead"));
        assert!(
            matches!(jobs.try_recv().unwrap(), Job::Load(_, View::Search(query), _) if query == "radiohead")
        );
        app.back();
        assert!(matches!(app.view, View::Home));
    }
}
