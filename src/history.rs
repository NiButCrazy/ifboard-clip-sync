use std::sync::Arc;

use crate::crypto::hash_of;
use crate::protocol::{ClipItem, now_ms};

const MAX_UNPINNED_COUNT: usize = 60;
const MAX_UNPINNED_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_UNPINNED_TOTAL_BYTES: usize = 24 * 1024 * 1024;
const MAX_SINGLE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ClipEntry {
    pub id: String,
    pub mime: String,
    pub data: Arc<[u8]>,
    pub file_path: Option<String>,
    pub from_id: String,
    pub from_name: String,
    pub ts: i64,
    pub pinned: bool,
    pub hash: String,
}

impl ClipEntry {
    pub fn is_text(&self) -> bool {
        self.file_path.is_none() && self.mime.starts_with("text/")
    }

    pub fn is_image(&self) -> bool {
        self.file_path.is_none() && self.mime.starts_with("image/")
    }

    pub fn is_file(&self) -> bool {
        self.file_path.is_some()
    }

    pub fn preview_text(&self) -> String {
        if self.is_text() {
            String::from_utf8_lossy(&self.data).into_owned()
        } else if self.is_image() {
            format!("[图片] {:.1} KB", self.data.len() as f64 / 1024.0)
        } else {
            self.file_path
                .clone()
                .unwrap_or_else(|| format!("[文件] {} ({} 字节)", self.mime, self.data.len()))
        }
    }
}

#[derive(Default)]
pub struct ClipHistory {
    items: Vec<ClipEntry>,
}

pub fn item_hash(mime: &str, data: &[u8], file_path: Option<&str>) -> String {
    match file_path {
        Some(p) => format!("file:{}", p.to_lowercase()),
        None => hash_of(mime, data),
    }
}

impl ClipHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 Pinned 降序、Ts 降序返回快照（Arc 共享原图字节，克隆成本极低）
    pub fn snapshot(&self) -> Vec<ClipEntry> {
        let mut v = self.items.clone();
        v.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.ts.cmp(&a.ts)));
        v
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 加入本地历史（不触发回发）。返回是否实际入库。
    pub fn add(
        &mut self,
        id: String,
        mime: String,
        data: Vec<u8>,
        file_path: Option<String>,
        from_id: String,
        from_name: String,
        ts: i64,
    ) -> bool {
        // 单张图片 > 8MB 直接整条不记（与 C# 实现一致）；空非文件条目不记
        if file_path.is_none() && data.is_empty() {
            return false;
        }
        if file_path.is_none() && mime.starts_with("image/") && data.len() > MAX_SINGLE_IMAGE_BYTES {
            return false;
        }
        let hash = item_hash(&mime, &data, file_path.as_deref());

        // 同 hash 去重：复用旧 Id/Data/Pinned 等，更新来源与时间
        let existing_idx = self.items.iter().position(|e| e.hash == hash);
        let (keep_id, keep_mime, keep_data, keep_file, keep_pinned) =
            if let Some(idx) = existing_idx {
                let old = self.items.remove(idx);
                (old.id, old.mime, old.data, old.file_path, old.pinned)
            } else {
                (id, mime, Arc::from(data), file_path, false)
            };

        self.items.push(ClipEntry {
            id: keep_id,
            mime: keep_mime,
            data: keep_data,
            file_path: keep_file,
            from_id,
            from_name,
            ts,
            pinned: keep_pinned,
            hash,
        });

        self.enforce_limits();
        true
    }

    pub fn add_item(&mut self, item: &ClipItem, from_name: &str) -> bool {
        self.add(
            item.id.clone(),
            item.mime.clone(),
            item.data.clone(),
            item.file.clone(),
            item.from.clone(),
            from_name.to_string(),
            item.ts,
        )
    }

    fn enforce_limits(&mut self) {
        // 1. 未置顶条数 <= 60
        loop {
            let unpinned_count = self.items.iter().filter(|e| !e.pinned).count();
            if unpinned_count <= MAX_UNPINNED_COUNT {
                break;
            }
            if !self.remove_oldest_unpinned() {
                break;
            }
        }
        // 2. 未置顶图片总字节 <= 16MB（只淘汰最旧的未置顶图片）
        loop {
            let img_bytes: usize = self
                .items
                .iter()
                .filter(|e| !e.pinned && e.is_image())
                .map(|e| e.data.len())
                .sum();
            if img_bytes <= MAX_UNPINNED_IMAGE_BYTES {
                break;
            }
            if !self.remove_oldest_unpinned_image() {
                break;
            }
        }
        // 3. 未置顶总字节（data + file_path）<= 24MB，保底至少留 1 条未置顶
        loop {
            let total: usize = self
                .items
                .iter()
                .filter(|e| !e.pinned)
                .map(|e| e.data.len() + e.file_path.as_ref().map_or(0, |s| s.len()))
                .sum();
            if total <= MAX_UNPINNED_TOTAL_BYTES || self.unpinned_count() <= 1 {
                break;
            }
            if !self.remove_oldest_unpinned() {
                break;
            }
        }
    }

    fn unpinned_count(&self) -> usize {
        self.items.iter().filter(|e| !e.pinned).count()
    }

    fn remove_oldest_unpinned(&mut self) -> bool {
        let victim = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.pinned)
            .min_by_key(|(_, e)| e.ts)
            .map(|(i, _)| i);
        match victim {
            Some(idx) => {
                self.items.remove(idx);
                true
            }
            None => false,
        }
    }

    fn remove_oldest_unpinned_image(&mut self) -> bool {
        let victim = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.pinned && e.is_image())
            .min_by_key(|(_, e)| e.ts)
            .map(|(i, _)| i);
        match victim {
            Some(idx) => {
                self.items.remove(idx);
                true
            }
            None => false,
        }
    }

    pub fn touch(&mut self, id: &str) -> bool {
        if let Some(e) = self.items.iter_mut().find(|e| e.id == id) {
            e.ts = now_ms();
            true
        } else {
            false
        }
    }

    pub fn toggle_pin(&mut self, id: &str) -> bool {
        if let Some(e) = self.items.iter_mut().find(|e| e.id == id) {
            e.pinned = !e.pinned;
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|e| e.id != id);
        self.items.len() != before
    }

    pub fn clear_unpinned(&mut self) {
        self.items.retain(|e| e.pinned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_preserves_id_pin_and_data() {
        let mut h = ClipHistory::new();
        assert!(h.add("id1".into(), "text/plain".into(), b"hello".to_vec(), None, "pc1".into(), "PC".into(), 100));
        assert!(h.toggle_pin("id1"));
        assert!(h.add("id2".into(), "text/plain".into(), b"hello".to_vec(), None, "pc1".into(), "PC".into(), 200));
        assert_eq!(h.len(), 1);
        let snap = h.snapshot();
        assert_eq!(snap[0].id, "id1");
        assert!(snap[0].pinned);
        assert_eq!(snap[0].ts, 200);

        // 图片 >8MB 整条不入库
        assert!(!h.add("imgbig".into(), "image/png".into(), vec![0u8; 8 * 1024 * 1024 + 1], None, "pc1".into(), "PC".into(), 300));
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn eviction_keeps_pinned_and_at_least_one_unpinned() {
        let mut h = ClipHistory::new();
        h.add("pin1".into(), "text/plain".into(), b"pinned".to_vec(), None, "pc1".into(), "PC".into(), 1);
        h.toggle_pin("pin1");
        for i in 0..70 {
            h.add(format!("t{i}"), "text/plain".into(), format!("item {i}").into_bytes(), None, "pc1".into(), "PC".into(), 10 + i);
        }        let unpinned = h.items.iter().filter(|e| !e.pinned).count();
        assert_eq!(unpinned, 60);
        assert!(h.items.iter().any(|e| e.id == "pin1"));

        // 单张 1MB 未置顶图片 20 张（内容各不相同）触发 16MB 图片字节上限淘汰，且不误删普通文本
        for i in 0..20 {
            let mut bytes = vec![1u8; 1024 * 1024];
            bytes[0] = i as u8;
            h.add(format!("img{i}"), "image/png".into(), bytes, None, "pc1".into(), "PC".into(), 100 + i);
        }
        let img_bytes: usize = h.items.iter().filter(|e| !e.pinned && e.is_image()).map(|e| e.data.len()).sum();
        assert!(img_bytes <= MAX_UNPINNED_IMAGE_BYTES);
        assert_eq!(h.items.iter().filter(|e| e.is_image()).count(), 16);
        assert_eq!(h.unpinned_count(), 59); // 每次 add 都内联执行三重淘汰后的精确结果
        assert_eq!(h.items.iter().filter(|e| e.is_text() && e.id != "pin1").count(), 43);
    }
}
