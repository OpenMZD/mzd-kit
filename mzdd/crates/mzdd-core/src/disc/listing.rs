// SPDX-License-Identifier: GPL-3.0-or-later
//! Folder browsing and the request queue for disc listings.
use super::*;
impl DiscController {
    pub(super) fn close_listing(&mut self) {
        self.list = None;
        if matches!(
            self.asking.map(|a| a.question),
            Some(FolderQuestion::Folders(_) | FolderQuestion::Tracks(_))
        ) {
            self.asking = None;
        }
    }

    pub(super) fn request_listing(
        &mut self,
        place: DiscPlace,
    ) -> Result<(), (AckStatus, &'static str)> {
        self.close_listing();
        if let Some(asking) = &mut self.asking {
            // Still wait for this answer, or it would be taken for the next one.
            asking.tries_left = 0;
        }
        self.wanted = Some(place);
        Ok(())
    }

    pub(super) fn ask(&mut self, question: FolderQuestion) {
        let tries_left = match question {
            FolderQuestion::Totals => 1,
            // Asked twice, it could lead two steps away.
            FolderQuestion::Open(DiscPlace::Parent | DiscPlace::Inside(_)) => 1,
            _ => LIST_TRIES,
        };
        self.asking = Some(Asking {
            question,
            tries_left,
            due_ms: 0,
        });
    }

    pub(super) fn ask_for_entries(&mut self, of_kind: DiscEntryKind) {
        let Some(list) = &self.list else { return };
        if of_kind == DiscEntryKind::Folder && list.folders > 0 {
            self.ask(FolderQuestion::Folders(1));
        } else if list.tracks > 0 {
            self.ask(FolderQuestion::Tracks(1));
        } else {
            self.asking = None;
        }
    }

    pub(super) fn needs_totals(&self, now_ms: u64) -> bool {
        self.state.tracks < self.state.track
            && self.list.is_none()
            && self.totals_tries > 0
            && now_ms >= self.totals_due_ms
    }

    pub(super) fn next_folder_request(&mut self, now_ms: u64) -> Option<DiscRequest> {
        if self.asking.is_none() {
            if let Some(place) = self.wanted.take() {
                self.ask(FolderQuestion::Open(place));
            } else if self.needs_totals(now_ms) {
                self.totals_tries -= 1;
                self.ask(FolderQuestion::Totals);
            }
        }
        let asking = self.asking.as_mut()?;
        if now_ms < asking.due_ms {
            return None;
        }
        let question = asking.question;
        if asking.tries_left == 0 {
            self.asking = None;
            match question {
                FolderQuestion::Open(_) if self.wanted.is_none() => {
                    self.listed.push(HalEvent::DiscList(DiscList::default()));
                }
                FolderQuestion::Folders(_) => self.ask_for_entries(DiscEntryKind::Track),
                _ => {}
            }
            return None;
        }
        asking.tries_left -= 1;
        asking.due_ms = now_ms + ANSWER_MS;
        let (folders, tracks) = self.list.as_ref().map_or((0, 0), |l| (l.folders, l.tracks));
        Some(match question {
            FolderQuestion::Totals => DiscRequest::OpenFolder(DiscPlace::Playing),
            FolderQuestion::Open(place) => {
                if matches!(place, DiscPlace::Parent | DiscPlace::Inside(_)) {
                    asking.due_ms = now_ms + ANSWER_MS * u64::from(LIST_TRIES);
                }
                DiscRequest::OpenFolder(place)
            }
            FolderQuestion::Folders(from) => DiscRequest::ListFolders { from, to: folders },
            FolderQuestion::Tracks(from) => DiscRequest::ListTracks { from, to: tracks },
        })
    }

    pub(super) fn on_folder(&mut self, folder: &DiscFolder, now_ms: u64) {
        let Some(question) = self.asking.map(|a| a.question) else {
            return;
        };
        let playing = match question {
            FolderQuestion::Totals => true,
            FolderQuestion::Open(place) => place == DiscPlace::Playing,
            FolderQuestion::Folders(_) | FolderQuestion::Tracks(_) => return,
        };
        self.asking = None;
        if playing && folder.tracks >= self.state.track {
            self.state.tracks = folder.tracks;
            if self.state.kind == DiscKind::Data {
                self.state.folder = Some(folder.number);
            }
        } else if playing {
            // The drive has not read all of it yet.
            self.totals_due_ms = now_ms + ANSWER_MS;
        }
        // A Guest that wants something else by now gets only that.
        if question == FolderQuestion::Totals || self.wanted.is_some() {
            return;
        }
        self.last_list_id = self.last_list_id.checked_add(1).unwrap_or(1);
        let head = DiscList {
            id: self.last_list_id,
            is_root: folder.is_root,
            folder: folder.number,
            folders: folder.folders,
            tracks: folder.tracks,
            entry: None,
        };
        self.listed.push(HalEvent::DiscList(head.clone()));
        self.list = Some(head);
        self.ask_for_entries(DiscEntryKind::Folder);
    }

    /// Entries are taken in order only: the drive may still be sending those of an older listing.
    pub(super) fn on_entry(&mut self, entry: &DiscEntry, now_ms: u64) {
        let (Some(asking), Some(list)) = (&mut self.asking, &self.list) else {
            return;
        };
        let (kind, index, count) = match asking.question {
            FolderQuestion::Folders(index) => (DiscEntryKind::Folder, index, list.folders),
            FolderQuestion::Tracks(index) => (DiscEntryKind::Track, index, list.tracks),
            _ => return,
        };
        if entry.kind != kind {
            return;
        }
        asking.due_ms = now_ms + ANSWER_MS;
        if entry.index != index {
            return;
        }
        asking.tries_left = LIST_TRIES;
        self.listed.push(HalEvent::DiscList(DiscList {
            entry: Some(entry.clone()),
            ..list.clone()
        }));
        if index < count {
            asking.question = match kind {
                DiscEntryKind::Folder => FolderQuestion::Folders(index + 1),
                DiscEntryKind::Track => FolderQuestion::Tracks(index + 1),
            };
        } else if kind == DiscEntryKind::Folder {
            self.ask_for_entries(DiscEntryKind::Track);
        } else {
            self.asking = None;
        }
    }
}
