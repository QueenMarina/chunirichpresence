use crate::logging::log_message as log;
use crate::memory;
use crate::types::Song;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

pub(crate) type SongsById = Arc<RwLock<HashMap<i32, Song>>>;

pub(crate) fn load_initial_songs() -> SongsById {
    log("Using checked song database reads (no game function calls); runtime song cache starts empty".to_string());
    Arc::new(RwLock::new(HashMap::new()))
}

pub(crate) fn start_songs_refresh(_: &SongsById) {
    log("External song JSON refresh disabled; song data is read from game memory".to_string());
}

pub(crate) fn get_song_by_id(shared_songs: &SongsById, song_id: i32) -> Option<Song> {
    if song_id < 0 {
        return None;
    }

    if let Some(song) = shared_songs
        .read()
        .ok()
        .and_then(|songs_map| songs_map.get(&song_id).cloned())
    {
        return Some(song);
    }

    let song = unsafe { memory::read_song_from_game(song_id) }?;

    if let Ok(mut songs_map) = shared_songs.write() {
        songs_map.entry(song_id).or_insert_with(|| song.clone());
    }

    Some(song)
}
