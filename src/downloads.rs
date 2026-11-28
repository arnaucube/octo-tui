use serde::Deserialize;
use std::time::Instant;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Acquisition {
    pub id: String,
    pub state: String,
    pub progress: Option<f64>,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    pub source: Option<String>,
    pub started_at: Option<String>,
    pub library_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Requesting,
    Requested,
    Queued,
    Searching,
    Downloading,
    Verifying,
    Importing,
    Done,
    Failed,
    Unknown,
}

pub struct Download {
    pub phase: Phase,
    progress: Option<f64>,
    source: Option<String>,
    pub unavailable: bool,
    pub last_seen: Instant,
    pub library_id: Option<String>,
    pub library_resolved: bool,
    pub resolve_pending: bool,
    pub next_resolve: Instant,
}

impl Download {
    pub fn requesting() -> Self {
        Self {
            phase: Phase::Requesting,
            progress: None,
            source: None,
            unavailable: false,
            last_seen: Instant::now(),
            library_id: None,
            library_resolved: false,
            resolve_pending: false,
            next_resolve: Instant::now(),
        }
    }
    pub fn in_flight(&self) -> bool {
        !matches!(self.phase, Phase::Done | Phase::Failed)
    }
    pub fn pollable(&self) -> bool {
        ((self.in_flight() && self.phase != Phase::Requesting)
            || (self.phase == Phase::Done && !self.library_resolved))
            && !self.unavailable
    }
    /// Keep server progress distinct from the client's request acknowledgement.
    pub fn update(&mut self, acquisition: &Acquisition) {
        self.phase = match acquisition.state.as_str() {
            "queued" => Phase::Queued,
            "searching" => Phase::Searching,
            "downloading" => Phase::Downloading,
            "verifying" => Phase::Verifying,
            "importing" => Phase::Importing,
            "done" => Phase::Done,
            "failed" => Phase::Failed,
            _ => Phase::Unknown,
        };
        self.progress = acquisition
            .progress
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0., 1.))
            .or_else(|| {
                acquisition
                    .bytes_done
                    .zip(acquisition.bytes_total)
                    .filter(|(_, total)| *total > 0)
                    .map(|(done, total)| (done as f64 / total as f64).clamp(0., 1.))
            });
        self.source = acquisition.source.clone().filter(|s| !s.trim().is_empty());
        if let Some(id) = acquisition
            .library_id
            .clone()
            .filter(|id| !id.trim().is_empty())
        {
            self.library_id = Some(id);
        }
        self.unavailable = false;
        self.last_seen = Instant::now();
    }
    pub fn label(&self) -> String {
        match self.phase {
            Phase::Requesting => "REQUEST".into(),
            Phase::Requested => "REQUESTED".into(),
            Phase::Queued => "QUEUED".into(),
            Phase::Searching => "SEARCHING".into(),
            Phase::Downloading => self
                .progress
                .map(|p| format!("↓ {:.0}%", p * 100.))
                .unwrap_or_else(|| "↓ FETCH".into()),
            Phase::Verifying => "VERIFYING".into(),
            Phase::Importing => "IMPORTING".into(),
            Phase::Done => "✓ ADDED".into(),
            Phase::Failed => "FAILED".into(),
            Phase::Unknown => "WAITING".into(),
        }
    }
    pub fn detail(&self) -> String {
        let mut detail = self.label();
        if let Some(source) = &self.source {
            detail.push_str(&format!(" · {source}"));
        }
        if self.phase == Phase::Done && !self.library_resolved {
            detail.push_str(" · waiting for library metadata");
        }
        if self.unavailable {
            detail.push_str(" · server status unavailable");
        }
        detail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_server_stage_keeps_polling_until_completion() {
        let mut download = Download::requesting();
        download.update(&Acquisition {
            state: "future-stage".into(),
            ..Default::default()
        });
        assert!(download.pollable());
        assert_eq!(download.label(), "WAITING");
        download.update(&Acquisition {
            state: "failed".into(),
            ..Default::default()
        });
        assert!(!download.pollable());
    }
    #[test]
    fn server_progress_uses_bytes_when_fraction_is_missing() {
        let mut download = Download::requesting();
        download.update(&Acquisition {
            state: "downloading".into(),
            bytes_done: Some(50),
            bytes_total: Some(200),
            source: Some("Soulseek".into()),
            ..Default::default()
        });
        assert_eq!(download.label(), "↓ 25%");
        assert!(download.detail().contains("Soulseek"));
        download.update(&Acquisition {
            state: "done".into(),
            ..Default::default()
        });
        assert!(download.pollable());
        download.library_resolved = true;
        assert!(!download.pollable());
        assert_eq!(download.label(), "✓ ADDED");
    }
}
