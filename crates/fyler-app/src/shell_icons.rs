//! Decoration only. Never request an arbitrary path supplied by edited text.
//! The runtime resolves individual icon keys against the live pane baseline.
use fyler_core::{
    EditorLine, PaneId,
    fileinfo::FileInfo,
    grammar,
    shell_menu::{SHELL_ICON_EDGE, ShellIcon},
};
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

pub fn key(
    pane: PaneId,
    changedtick: u64,
    line: &EditorLine,
    next: Option<&EditorLine>,
    infos: &HashMap<fyler_core::EntryId, FileInfo>,
) -> Option<(ShellIcon, bool)> {
    let grammar::PrefixParse::WithId { id, rest } = grammar::split_id_prefix(&line.text) else {
        return None;
    };
    let (indent, display) = grammar::split_indent(rest);
    let (name, dir) = grammar::split_dir_suffix(display);
    let info = infos.get(&id);
    let cloud = info.is_some_and(|i| i.is_placeholder);
    let key = if dir {
        let expanded = next.is_some_and(|n| {
            matches!(grammar::split_id_prefix(&n.text),
                grammar::PrefixParse::WithId{rest,..} if grammar::split_indent(rest).0>indent)
        });
        ShellIcon::Folder { expanded }
    } else {
        let extension = Path::new(name)
            .extension()
            .and_then(|v| v.to_str())
            .filter(|v| v.len() <= 32)
            .map(str::to_lowercase)
            .filter(|v| {
                v.len() <= 32
                    && v.chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
            })
            .unwrap_or_default();
        if info.is_some() && !cloud && matches!(extension.as_str(), "exe" | "ico") {
            ShellIcon::Individual {
                pane: pane.get(),
                changedtick: Some(changedtick),
                entry: id,
                extension,
            }
        } else {
            ShellIcon::FileType(extension)
        }
    };
    Some((key, cloud))
}

pub fn bgra(mut pixels: Vec<u8>) -> Option<Vec<u8>> {
    if pixels.len() != SHELL_ICON_EDGE.pow(2) * 4 {
        return None;
    }
    for p in pixels.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Some(pixels)
}

const CAPACITY: usize = 128;
const OUTSTANDING: usize = 8;
enum State<T> {
    Pending,
    Ready(Option<T>),
}
struct Item<T> {
    state: State<T>,
    expires: Instant,
    touched: Instant,
}
pub struct Cache<T> {
    entries: HashMap<ShellIcon, Item<T>>,
    requests: Vec<ShellIcon>,
    pending: usize,
}
impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            requests: Vec::new(),
            pending: 0,
        }
    }
}
impl<T: Clone> Cache<T> {
    pub fn begin_frame(&mut self, now: Instant, mut release: impl FnMut(T)) {
        let full = self.entries.len() >= CAPACITY;
        self.entries.retain(|_, item| {
            if item.expires <= now
                || (full
                    && matches!(&item.state, State::Ready(_))
                    && now.saturating_duration_since(item.touched) > Duration::from_secs(2))
            {
                match &item.state {
                    State::Pending => self.pending -= 1,
                    State::Ready(Some(texture)) => release(texture.clone()),
                    State::Ready(None) => {}
                }
                false
            } else {
                true
            }
        });
    }
    pub fn lookup(&mut self, key: ShellIcon, now: Instant) -> Option<T> {
        if let Some(item) = self.entries.get_mut(&key) {
            item.touched = now;
            return match &item.state {
                State::Ready(texture) => texture.clone(),
                State::Pending => None,
            };
        }
        if self.pending < OUTSTANDING && self.entries.len() < CAPACITY {
            self.requests.push(key.clone());
            self.pending += 1;
            self.entries.insert(
                key,
                Item {
                    state: State::Pending,
                    touched: now,
                    expires: now + Duration::from_secs(45),
                },
            );
        }
        None
    }
    pub fn requests(&mut self) -> Vec<ShellIcon> {
        std::mem::take(&mut self.requests)
    }
    pub fn receive(&mut self, key: &ShellIcon, texture: impl FnOnce() -> Option<T>, now: Instant) {
        if let Some(item) = self.entries.get_mut(key)
            && matches!(item.state, State::Pending)
        {
            self.pending -= 1;
            let image = texture();
            item.expires = now + Duration::from_secs(if image.is_some() { 300 } else { 20 });
            item.state = State::Ready(image);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyler_core::EntryId;
    #[test]
    fn only_known_local_individuals_can_request_paths() {
        let id = PaneId::new(4);
        let entry = EntryId(9);
        let file = EditorLine::new("/009 \tTool.EXE");
        let mut infos = HashMap::new();
        assert_eq!(
            key(id, 7, &file, None, &infos),
            Some((ShellIcon::FileType("exe".into()), false))
        );
        infos.insert(
            entry,
            FileInfo {
                size: Some(4),
                modified: None,
                is_placeholder: true,
            },
        );
        assert_eq!(
            key(id, 7, &file, None, &infos),
            Some((ShellIcon::FileType("exe".into()), true))
        );
        infos.get_mut(&entry).unwrap().is_placeholder = false;
        assert_ne!(
            key(id, 7, &file, None, &infos),
            key(id, 8, &file, None, &infos)
        );
        assert_eq!(
            key(id, 7, &file, None, &infos),
            Some((
                ShellIcon::Individual {
                    pane: 4,
                    changedtick: Some(7),
                    entry,
                    extension: "exe".into()
                },
                false
            ))
        );
        assert_eq!(
            key(id, 7, &EditorLine::new("/008 src/"), Some(&file), &infos),
            Some((ShellIcon::Folder { expanded: true }, false))
        );
        assert_eq!(
            key(id, 7, &EditorLine::new("unsaved.exe"), None, &infos),
            None
        );
        assert_eq!(
            key(id, 7, &EditorLine::new("/009 x.a b"), None, &infos),
            Some((ShellIcon::FileType(String::new()), false))
        );
    }
    #[test]
    fn cache_budgets_pending_keys_and_ignores_late_unrelated_icons() {
        let mut cache = Cache::<u32>::default();
        let now = Instant::now();
        let ext = |n: usize| ShellIcon::FileType(format!("ext{n}"));
        for i in 0..200 {
            cache.lookup(ext(i), now);
        }
        assert_eq!(cache.requests().len(), OUTSTANDING);
        cache.receive(&ext(10), || panic!("not requested"), now);
        cache.receive(&ext(0), || Some(7), now);
        cache.receive(&ext(0), || panic!("duplicate"), now);
        cache.receive(&ext(1), || None, now);
        assert_eq!(cache.lookup(ext(0), now), Some(7));
        assert_eq!(cache.lookup(ext(1), now), None);
        assert!(cache.requests().is_empty());
        let later = now + Duration::from_secs(46);
        cache.begin_frame(later, |_| panic!("still visible"));
        assert_eq!(cache.pending, 0);
        assert_eq!(cache.lookup(ext(0), later), Some(7));
        cache.receive(&ext(3), || panic!("old request"), later);
        let mut released = vec![];
        cache.begin_frame(now + Duration::from_secs(301), |v| released.push(v));
        assert_eq!(released, [7]);
        assert!(cache.entries.is_empty());
        assert!(bgra(vec![1, 2, 3, 4]).is_none());
        assert_eq!(
            &bgra([1, 2, 3, 4].repeat(SHELL_ICON_EDGE.pow(2))).unwrap()[..4],
            &[3, 2, 1, 4]
        );
    }
}
