//! The promotion: the receiver becomes the coordinator of its own group and goes on with our stream by itself.
//!
//! The speaker takes title and cover only with it, so a metadata refresh (refresh.rs) repeats it.
use std::sync::atomic::Ordering::Relaxed;

use crate::audio::protocol as proto;
use crate::room::features::{Feature, Features};
use crate::room::session::Session;
use crate::speakers::commands::Stream;
use crate::speakers::soap::Result;
use crate::track::didl::build_didl;

pub enum Promotion {
    /// not tried before this time
    Due(f64),
    Refused,
    Accepted(Accepted),
}

/// What the receiver accepted.
pub struct Accepted {
    pub at: f64,
    pub source: Option<Feature>,
    pub source_uuid: String,
    pub stream: Stream,
}

fn name(source: Option<Feature>) -> String {
    source.map_or("empty".into(), |s| s.to_string())
}

/// `first` and then nothing, if that is a difference.
fn or_empty(first: String) -> Vec<String> {
    if first.is_empty() { vec![first] } else { vec![first, String::new()] }
}

impl Accepted {
    pub fn source_name(&self) -> String {
        name(self.source)
    }
}

impl Session {
    /// Neither metadata nor a bonded speaker nor the source may cost the audio: go on without them if refused.
    pub(crate) fn run_promotion(&self, features: &Features) -> Promotion {
        let (Some(ip), Some(before), Some(audio), Some(helper)) = (self.ip, &self.before, &self.audio, &self.helper)
        else {
            return Promotion::Refused;
        };
        let (slug, uuid) = (&self.room.player.slug, &self.room.player.uuid);
        let bonded: Vec<&str> = before.members.iter().map(String::as_str).filter(|m| m != uuid).collect();
        let metadata = if self.ctx.config.get().promotion { self.metadata() } else { String::new() };
        let helper = helper.uuid();
        for (source, source_uuid) in self.sources(helper, features) {
            let transport = proto::transport_settings(&self.ctx.local_ip.to_string(), audio.clock_port(), &source_uuid);
            for others in or_empty(bonded.join(",")) {
                let stream = Stream { others, transport: transport.clone(), uri: proto::stream_uri(uuid) };
                for metadata in or_empty(metadata.clone()) {
                    let with = if metadata.is_empty() { "" } else { ", with metadata" };
                    let what = format!("source={}", name(source));
                    match self.ctx.speakers.become_coordinator(ip, helper, &before.group, &stream, &metadata) {
                        Ok(()) => {
                            log!("[{slug}] promotion ok (clock requests={}, {what}{with})", audio.clock_requests());
                            return Promotion::Accepted(Accepted { at: self.ctx.now(), source, source_uuid, stream });
                        }
                        Err(e) => log!("[{slug}] promotion ({what}, OtherMembers='{}'{with}) ERROR: {e}", stream.others),
                    }
                }
            }
        }
        Promotion::Refused
    }

    /// Once more with the current metadata, now with the receiver itself as the coordinator before.
    pub(crate) fn repeat_promotion(&self, stream: &Stream) -> Result<()> {
        let uuid = &self.room.player.uuid;
        let ip = self.ip.ok_or("receiver IP unknown")?;
        let group = self.ctx.speakers.group_state(ip, uuid)?.id;
        if group.is_empty() {
            return Err("receiver no longer coordinates a group".into());
        }
        self.ctx.speakers.become_coordinator(ip, uuid, &group, stream, &self.metadata())
    }

    /// What to offer as the source of the stream, the last value of the TransportSettings.
    ///
    /// With the UUID of a speaker that has a line-in (e.g. a Play:5) the receiver reports PLAYING; a speaker without
    /// one is refused (HTTP 500). Without a source the receiver plays, too, but reports PAUSED_PLAYBACK. That always
    /// works. A speaker other than the helper is not involved in the stream.
    fn sources(&self, helper: &str, features: &Features) -> Vec<(Option<Feature>, String)> {
        let mut out = Vec::new();
        if self.ctx.config.get().helper_as_source {
            let line_in = self.ctx.directory.audio_in_uuids();
            let source = if line_in.iter().any(|u| u == helper) {
                Some((Feature::HelperSource, helper.to_string()))
            } else {
                line_in.into_iter().find(|u| *u != self.room.player.uuid).map(|u| (Feature::PeerSource, u))
            };
            out.extend(source.filter(|s| features.enabled(s.0, self.ctx.now())).map(|(f, uuid)| (Some(f), uuid)));
        }
        out.push((None, String::new()));
        out
    }

    /// Title and cover of what the room plays, "" while nothing is known.
    fn metadata(&self) -> String {
        let (player, mut track) = (&self.room.player, self.room.meta.track());
        if track.title.is_empty() && track.cover.is_none() {
            return String::new();
        }
        if track.title.is_empty() {
            track.title.clone_from(&player.airplay_name);
        }
        let port = self.ctx.http_port.load(Relaxed);
        let cover = track.cover.as_ref().filter(|_| port != 0);
        let url = cover.map(|hash| format!("http://{}:{port}/cover/{}?v={hash}", self.ctx.local_ip, player.slug));
        build_didl(&track, url.as_deref(), &proto::stream_uri(&player.uuid), self.room.meta.duration_s())
    }
}
