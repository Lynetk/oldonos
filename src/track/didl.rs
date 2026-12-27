//! DIDL-Lite: title and cover in the form the speakers and the Sonos app want them.
use crate::speakers::soap::escape;
use crate::track::nowplaying::Track;

fn quoted(text: &str) -> String {
    escape(text).replace('"', "&quot;").replace('\'', "&apos;")
}

/// H:MM:SS.mmm
fn format_duration(seconds: f64) -> String {
    let ms = (seconds * 1000.0).round_ties_even().max(0.0) as u64;
    format!("{}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

pub fn build_didl(track: &Track, cover_url: Option<&str>, uri: &str, duration_s: Option<f64>) -> String {
    let duration = duration_s.map_or(String::new(), |s| format!(" duration=\"{}\"", format_duration(s)));
    let element = |name: &str, value: &str| match value {
        "" => String::new(),
        _ => format!("<{name}>{}</{name}>", quoted(value)),
    };
    format!(
        "<DIDL-Lite xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
         xmlns:r=\"urn:schemas-rinconnetworks-com:metadata-1-0/\" \
         xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\">\
         <item id=\"-1\" parentID=\"-1\" restricted=\"true\">\
         <res protocolInfo=\"x-rincon-stream:*:*:*\"{duration}>{}</res>\
         <dc:title>{}</dc:title>{}{}{}\
         <upnp:class>object.item.audioItem.musicTrack</upnp:class></item></DIDL-Lite>",
        quoted(uri),
        quoted(&track.title),
        element("dc:creator", &track.artist),
        element("upnp:album", &track.album),
        element("upnp:albumArtURI", cover_url.unwrap_or("")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases are in tests/known.json.
    #[test]
    fn same_as_the_python_version() {
        let known: serde_json::Value = serde_json::from_str(include_str!("../../tests/known.json")).unwrap();
        for case in known["duration"].as_array().unwrap() {
            assert_eq!(format_duration(case[0].as_f64().unwrap()), case[1].as_str().unwrap(), "{case}");
        }
        for case in known["didl"].as_array().unwrap() {
            let text = |i: usize| case[i].as_str().unwrap_or("").to_string();
            let track = Track { title: text(0), artist: text(1), album: text(2), cover: None };
            assert_eq!(build_didl(&track, case[3].as_str(), &text(4), case[5].as_f64()), text(6));
        }
    }
}
