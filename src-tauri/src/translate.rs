use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

pub struct Translator {
    client: Client,
    cache: Arc<Mutex<HashMap<(String, String), String>>>,
    concurrency_limit: Arc<Semaphore>,
}

/// Returns true for tokens that should not be translated (handles, URLs, numbers, symbols).
pub fn should_skip_translation(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }

    // @username / handle without whitespace
    if trimmed.starts_with('@') && !trimmed.chars().any(|c| c.is_whitespace()) {
        return true;
    }

    // URLs without whitespace
    let lower = trimmed.to_lowercase();
    if !trimmed.chars().any(|c| c.is_whitespace())
        && (lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("www."))
    {
        return true;
    }

    // Pure numbers, dates, versions, or punctuation with no alphabetic/CJK letters
    let has_letter = trimmed.chars().any(|c| c.is_alphabetic());
    if !has_letter {
        return true;
    }

    // Single ASCII character / meaningless tiny symbol
    if trimmed.chars().count() <= 1 && trimmed.is_ascii() {
        return true;
    }

    false
}

fn parse_google_translate_json(json: &Value) -> Option<String> {
    let sentences = json.get(0)?.as_array()?;
    let mut full = String::new();
    for s in sentences {
        if let Some(part) = s.get(0).and_then(|v| v.as_str()) {
            full.push_str(part);
        }
    }
    if full.trim().is_empty() {
        None
    } else {
        Some(full)
    }
}

fn chunk_texts_for_batch(items: &[String]) -> Vec<Vec<usize>> {
    const MAX_ITEMS_PER_BATCH: usize = 12;
    const MAX_CHARS_PER_BATCH: usize = 900;

    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_chars = 0usize;

    for (idx, item) in items.iter().enumerate() {
        let item_len = item.chars().count();
        // Items that contain newlines cannot safely be joined by '\n'
        if item.contains('\n') {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                current_chars = 0;
            }
            chunks.push(vec![idx]);
            continue;
        }

        if !current.is_empty()
            && (current.len() >= MAX_ITEMS_PER_BATCH
                || current_chars + item_len + 1 > MAX_CHARS_PER_BATCH)
        {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }

        current_chars += item_len + 1;
        current.push(idx);
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

impl Translator {
    pub fn new() -> Self {
        Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(8))
                .build()
                .unwrap_or_default(),
            cache: Arc::new(Mutex::new(HashMap::new())),
            concurrency_limit: Arc::new(Semaphore::new(4)),
        }
    }

    async fn fetch_translation_with_retry(
        client: &Client,
        sem: &Semaphore,
        text: &str,
        target_lang: &str,
    ) -> Result<String, String> {
        let encoded = urlencoding::encode(text);
        let url = format!(
            "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&q={}",
            target_lang, encoded
        );

        for attempt in 0..2 {
            let _permit = sem.acquire().await.map_err(|e| e.to_string())?;
            let resp = client
                .get(&url)
                .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
                .send()
                .await
                .map_err(|e| format!("Network request failed: {}", e))?;

            if resp.status().as_u16() == 429 && attempt == 0 {
                drop(_permit);
                tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                continue;
            }

            if !resp.status().is_success() {
                return Err(format!("Translation service returned HTTP {}", resp.status()));
            }

            let json: Value = resp
                .json()
                .await
                .map_err(|e| format!("Failed to parse translation response: {}", e))?;

            return parse_google_translate_json(&json)
                .ok_or_else(|| "Empty translation response".to_string());
        }

        Err("Translation request failed after retry".to_string())
    }

    /// Translates a single text using the zero-key Google web translation endpoint.
    pub async fn translate_text(
        &self,
        text: &str,
        target_lang: &str,
    ) -> Result<String, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        if should_skip_translation(trimmed) {
            return Ok(trimmed.to_string());
        }

        {
            let cache = self.cache.lock().unwrap();
            if let Some(hit) = cache.get(&(target_lang.to_string(), trimmed.to_string())) {
                return Ok(hit.clone());
            }
        }

        let result = Self::fetch_translation_with_retry(
            &self.client,
            &self.concurrency_limit,
            trimmed,
            target_lang,
        )
        .await?;

        {
            let mut cache = self.cache.lock().unwrap();
            if cache.len() > 3000 {
                cache.clear();
            }
            cache.insert((target_lang.to_string(), trimmed.to_string()), result.clone());
        }

        Ok(result)
    }

    /// Batch translates multiple lines with deduplication, chunked batching,
    /// automatic single-line fallback, 429 retry, and failure-safe caching.
    pub async fn batch_translate(
        &self,
        lines: &[String],
        target_lang: &str,
    ) -> Vec<String> {
        let mut results = vec![String::new(); lines.len()];
        let mut missing_map: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unique_missing: Vec<String> = Vec::new();

        // 1. Handle skippable tokens, cache hits, and deduplicate misses
        {
            let cache = self.cache.lock().unwrap();
            for (i, line) in lines.iter().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    results[i] = String::new();
                } else if should_skip_translation(trimmed) {
                    results[i] = trimmed.to_string();
                } else if let Some(hit) = cache.get(&(target_lang.to_string(), trimmed.to_string()))
                {
                    results[i] = hit.clone();
                } else {
                    missing_map
                        .entry(trimmed.to_string())
                        .or_insert_with(|| {
                            unique_missing.push(trimmed.to_string());
                            Vec::new()
                        })
                        .push(i);
                }
            }
        }

        if unique_missing.is_empty() {
            return results;
        }

        // 2. Chunk unique texts for batch API requests with fallback to single-line concurrent fetches
        let chunks = chunk_texts_for_batch(&unique_missing);
        let mut translated_pairs: Vec<(String, String)> = Vec::new();
        let mut chunk_handles = Vec::new();

        for chunk_indices in chunks {
            let chunk_items: Vec<String> = chunk_indices
                .iter()
                .map(|&idx| unique_missing[idx].clone())
                .collect();
            let client = self.client.clone();
            let sem = self.concurrency_limit.clone();
            let target = target_lang.to_string();

            chunk_handles.push(tokio::spawn(async move {
                // Attempt combined newline-delimited request when chunk has multiple lines
                if chunk_items.len() > 1 {
                    let joined = chunk_items.join("\n");
                    if let Ok(combined) =
                        Self::fetch_translation_with_retry(&client, &sem, &joined, &target).await
                    {
                        let split_lines: Vec<String> = combined
                            .trim_end_matches('\n')
                            .split('\n')
                            .map(|s| s.trim().to_string())
                            .collect();

                        if split_lines.len() == chunk_items.len()
                            && split_lines.iter().all(|s| !s.is_empty())
                        {
                            return chunk_items
                                .into_iter()
                                .zip(split_lines)
                                .map(|(orig, trans)| (orig, Some(trans)))
                                .collect::<Vec<_>>();
                        }
                    }
                }

                // Fallback (or single-item chunk): translate each item concurrently
                let mut single_handles = Vec::new();
                for item in chunk_items {
                    let c = client.clone();
                    let s = sem.clone();
                    let t = target.clone();
                    single_handles.push(tokio::spawn(async move {
                        let res = Self::fetch_translation_with_retry(&c, &s, &item, &t)
                            .await
                            .ok();
                        (item, res)
                    }));
                }

                let mut out = Vec::new();
                for h in single_handles {
                    if let Ok(pair) = h.await {
                        out.push(pair);
                    }
                }
                out
            }));
        }

        for handle in chunk_handles {
            if let Ok(items) = handle.await {
                for (orig, maybe_trans) in items {
                    let final_text = match maybe_trans {
                        Some(trans) => {
                            translated_pairs.push((orig.clone(), trans.clone()));
                            trans
                        }
                        // Never cache failed translations
                        None => orig.clone(),
                    };

                    if let Some(indices) = missing_map.get(&orig) {
                        for &idx in indices {
                            results[idx] = final_text.clone();
                        }
                    }
                }
            }
        }

        // Fill any remaining unpopulated slots with original text (never cached)
        for (orig, indices) in missing_map {
            for idx in indices {
                if results[idx].is_empty() {
                    results[idx] = orig.clone();
                }
            }
        }

        // 3. Only write successful translations to cache
        if !translated_pairs.is_empty() {
            let mut cache = self.cache.lock().unwrap();
            if cache.len() + translated_pairs.len() > 3000 {
                cache.clear();
            }
            for (orig, trans) in translated_pairs {
                cache.insert((target_lang.to_string(), orig), trans);
            }
        }

        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_skip_translation() {
        assert!(should_skip_translation(""));
        assert!(should_skip_translation("   "));
        assert!(should_skip_translation("@cornming"));
        assert!(should_skip_translation("https://example.com/docs"));
        assert!(should_skip_translation("www.github.com"));
        assert!(should_skip_translation("2.0"));
        assert!(should_skip_translation("2026-12-02"));
        assert!(should_skip_translation("..."));
        assert!(should_skip_translation("x"));

        assert!(!should_skip_translation("Themes"));
        assert!(!should_skip_translation("GitHub 2.0"));
        assert!(!should_skip_translation("Use bundled git"));
        assert!(!should_skip_translation("@mention someone in chat"));
    }

    #[test]
    fn test_chunk_texts_for_batch_respects_limits() {
        let items: Vec<String> = (0..15).map(|i| format!("Setting item {}", i)).collect();
        let chunks = chunk_texts_for_batch(&items);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 12);
        assert_eq!(chunks[1].len(), 3);
    }

    #[tokio::test]
    async fn test_batch_translate_uses_cache_and_skips_tokens() {
        let translator = Translator::new();
        {
            let mut cache = translator.cache.lock().unwrap();
            cache.insert(
                ("zh-TW".to_string(), "Themes".to_string()),
                "主題".to_string(),
            );
        }

        let input = vec![
            "@cornming".to_string(),
            "Themes".to_string(),
            "2.0".to_string(),
            "Themes".to_string(),
        ];
        let out = translator.batch_translate(&input, "zh-TW").await;
        assert_eq!(out, vec!["@cornming", "主題", "2.0", "主題"]);
    }
}
