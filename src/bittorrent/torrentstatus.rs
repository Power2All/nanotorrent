// Port of src/picotorrent/bittorrent/torrentstatus.hpp

use chrono::{DateTime, Local};

// The original enum also had a resume-data-checking state, which librqbit has
// no equivalent of. Queued is NanoTorrent's own: paused by the queue limits,
// not by the user.
//
// Serialized as the web interface's wire names - "downloading_paused" - so a
// variant rename changes them: the page and the visual-check scripts read
// these strings.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Unknown,
    Error,
    CheckingFiles,
    Downloading,
    DownloadingMetadata,
    DownloadingPaused,
    Uploading,
    UploadingPaused,
    /// Waiting for a download slot - paused by the queue, which starts it
    /// again when one frees up.
    DownloadingQueued,
    /// Waiting for a seeding slot, as above.
    UploadingQueued,
}

/// Snapshot of a torrent's status - mirrors the C++ TorrentStatus struct.
#[derive(Clone, Debug, Default)]
pub struct TorrentStatus {
    pub added_on: DateTime<Local>,
    pub all_time_download: i64,
    pub all_time_upload: i64,
    pub availability: f32,
    pub completed_on: Option<DateTime<Local>>,
    pub download_payload_rate: i64,
    pub error: String,
    pub eta: Option<std::time::Duration>,
    /// The v1 (SHA-1) info hash, when the torrent has one. A pure v2 torrent
    /// does not, which is the whole reason this is an Option.
    pub info_hash_v1: Option<String>,
    /// The v2 (SHA-256) info hash, when the torrent has one - so a v2 or a
    /// hybrid torrent. `None` on the plain v1 torrents that are still most of
    /// what exists.
    ///
    /// Both are `None` until the metadata resolves: a magnet has an id before
    /// it has an info dictionary to hash.
    pub info_hash_v2: Option<String>,
    /// The identity librqbit knows the torrent by, and the key every lookup
    /// here uses. Always present, unlike the two above.
    pub info_hash: String,
    pub label_id: Option<i32>,
    pub label_name: String,
    pub name: String,
    pub paused: bool,
    pub peers_current: i64,
    pub peers_total: i64,
    pub progress: f32,
    pub queue_position: i64,
    pub ratio: f32,
    pub save_path: String,
    pub seeds_current: i64,
    pub seeds_total: i64,
    pub state: State,
    pub total_wanted: i64,
    pub total_wanted_remaining: i64,
    pub upload_payload_rate: i64,
}

#[cfg(test)]
mod tests {
    /// The web interface's names for the states, which the page and the
    /// visual-check scripts match on.
    #[test]
    fn states_have_their_wire_names() {
        use super::State::*;
        let names: Vec<String> = [Unknown, Error, CheckingFiles, Downloading, DownloadingMetadata, DownloadingPaused, Uploading, UploadingPaused, DownloadingQueued, UploadingQueued]
            .iter()
            .map(|s| serde_json::to_string(s).unwrap())
            .collect();
        assert_eq!(
            names.join(","),
            r#""unknown","error","checking_files","downloading","downloading_metadata","downloading_paused","uploading","uploading_paused","downloading_queued","uploading_queued""#
        );
    }
}
