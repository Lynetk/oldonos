//! Which songs are new: one line for all rooms that change together.
use std::collections::HashMap;

#[derive(Default)]
pub struct Songs {
    /// by room key: what was there a second ago
    seen: HashMap<String, String>,
    told: HashMap<String, String>,
}

impl Songs {
    /// Once per second: key, name and song of the rooms that play. A song counts once it has stayed for a second, because
    /// title and artist may come one after the other; between two songs there may be none.
    /// -> the room, empty if it is not the only one that plays, and the song
    pub fn update(&mut self, playing: &[(String, String, Option<String>)]) -> Vec<(String, String)> {
        self.told.retain(|slug, _| playing.iter().any(|(s, _, _)| s == slug));
        let mut news = Vec::new();
        for (slug, name, song) in playing {
            let Some(song) = song else { continue };
            if self.told.get(slug) == Some(song) || self.seen.get(slug) != Some(song) {
                continue;
            }
            // the others follow within seconds, how many cannot be known yet
            if !self.told.values().any(|told| told == song) {
                news.push((if playing.len() == 1 { name.clone() } else { String::new() }, song.clone()));
            }
            self.told.insert(slug.clone(), song.clone());
        }
        self.seen = playing.iter().filter_map(|(slug, _, song)| Some((slug.clone(), song.clone()?))).collect();
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_for_rooms_that_change_together() {
        let mut songs = Songs::default();
        let mut second = |rooms: &[(&str, &str)]| {
            let song = |s: &str| (!s.is_empty()).then(|| s.to_string());
            let rooms: Vec<_> = rooms.iter().map(|(r, s)| (r.to_lowercase(), r.to_string(), song(s))).collect();
            songs.update(&rooms).into_iter().map(|(who, song)| format!("{who}: {song}")).collect::<Vec<_>>()
        };
        let none: [&str; 0] = [];
        assert_eq!(second(&[("Office", "One")]), none);
        assert_eq!(second(&[("Office", "One – Band")]), none); // the artist came later
        assert_eq!(second(&[("Office", "One – Band")]), ["Office: One – Band"]);
        assert_eq!(second(&[("Office", "")]), none); // no title for some seconds
        assert_eq!(second(&[("Office", "One – Band")]), none);
        assert_eq!(second(&[("Office", "One – Band"), ("Hall", "One – Band")]), none);
        assert_eq!(second(&[("Office", "One – Band"), ("Hall", "One – Band")]), none); // joins
        assert_eq!(second(&[("Office", "Two"), ("Hall", "One – Band")]), none);
        assert_eq!(second(&[("Office", "Two"), ("Hall", "One – Band")]), [": Two"]);
        assert_eq!(second(&[("Office", "Two"), ("Hall", "Two")]), none);
        assert_eq!(second(&[("Office", "Two"), ("Hall", "Two")]), none); // some seconds later
        second(&[("Office", "Three"), ("Hall", "Three")]);
        assert_eq!(second(&[("Office", "Three"), ("Hall", "Three")]), [": Three"]);
        assert_eq!(second(&[]), none);
        second(&[("Office", "Two")]);
        assert_eq!(second(&[("Office", "Two")]), ["Office: Two"]); // started again
    }
}
