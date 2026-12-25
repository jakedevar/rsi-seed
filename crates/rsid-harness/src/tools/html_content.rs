use std::sync::atomic::{AtomicBool, Ordering};

/// A parsed page nested deeper than this is refused. The Markdown walk is
/// recursive, so an adversarial page of a million nested `<div>` would
/// otherwise overflow the thread stack and take the daemon down.
pub const MAX_DOM_DEPTH: usize = 256;
// #7977: an extraction shorter than this many Markdown bytes is distrusted and the page is returned whole.
const MIN_EXTRACTED_BYTES: usize = 80;
pub const CONVERSION_CANCELLED: &str = "web_fetch_failed: fetch cancelled";

#[derive(Debug)]
pub struct Converted {
    pub markdown: String,
    pub dropped_bytes: usize,
}

const SKIPPED_TAGS: [&str; 8] = [
    "script", "style", "noscript", "head", "svg", "canvas", "iframe", "template",
];
const CHROME_TAGS: [&str; 3] = ["nav", "aside", "footer"];

fn converter_skipping(chrome: bool) -> htmd::HtmlToMarkdown {
    let mut skipped = SKIPPED_TAGS.to_vec();
    if chrome {
        skipped.extend(CHROME_TAGS);
    }
    htmd::HtmlToMarkdown::builder().skip_tags(skipped).build()
}

/// #7977: the page's content root: `<main>`, else `role="main"`, else the first `<article>`.
fn content_root<'a>(tree: &'a htmd::node::Tree) -> Option<htmd::node::Node<'a>> {
    let root = tree.root();
    root.find(|node| node.tag_name() == Some("main"))
        .or_else(|| root.find(|node| node.attr("role").is_some_and(|role| &*role == "main")))
        .or_else(|| root.find(|node| node.tag_name() == Some("article")))
}

pub fn extract_html(html: &str, raw: bool, stop: &AtomicBool) -> Result<Converted, String> {
    let stopped = || stop.load(Ordering::Relaxed);
    if stopped() {
        return Err(CONVERSION_CANCELLED.to_string());
    }
    let converter = converter_skipping(false);
    let tree = converter
        .html_to_tree(html)
        .map_err(|error| format!("web_fetch_failed: could not parse HTML: {error}"))?;
    if stopped() {
        return Err(CONVERSION_CANCELLED.to_string());
    }
    if dom_deeper_than(tree.root(), MAX_DOM_DEPTH) {
        return Err(format!(
            "web_fetch_failed: the page is nested more than {MAX_DOM_DEPTH} levels deep"
        ));
    }
    if stopped() {
        return Err(CONVERSION_CANCELLED.to_string());
    }
    let convert_error =
        |error: std::io::Error| format!("web_fetch_failed: could not convert HTML: {error}");
    let full = converter.convert(&tree).map_err(convert_error)?;
    if raw {
        return Ok(Converted {
            markdown: full,
            dropped_bytes: 0,
        });
    }
    let dropped = |kept: &str| full.len().saturating_sub(kept.len());
    if let Some(root) = content_root(&tree) {
        let main = converter.convert(&root).map_err(convert_error)?;
        if main.trim().len() >= MIN_EXTRACTED_BYTES {
            return Ok(Converted {
                dropped_bytes: dropped(&main),
                markdown: main,
            });
        }
    }
    if stopped() {
        return Err(CONVERSION_CANCELLED.to_string());
    }
    let stripped = converter_skipping(true)
        .convert(&tree)
        .map_err(convert_error)?;
    if stripped.trim().len() >= MIN_EXTRACTED_BYTES {
        return Ok(Converted {
            dropped_bytes: dropped(&stripped),
            markdown: stripped,
        });
    }
    Ok(Converted {
        markdown: full,
        dropped_bytes: 0,
    })
}

/// Whether the tree is deeper than `limit`, walked without recursion.
fn dom_deeper_than(root: htmd::node::Node<'_>, limit: usize) -> bool {
    let mut pending = vec![(root, 0_usize)];
    while let Some((node, depth)) = pending.pop() {
        if depth > limit {
            return true;
        }
        let mut child = node.first_child();
        while let Some(current) = child {
            child = current.next_sibling();
            pending.push((current, depth + 1));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(html: &str, raw: bool) -> Converted {
        extract_html(html, raw, &AtomicBool::new(false)).unwrap()
    }

    fn nav_page() -> String {
        let nav: String = (0..300)
            .map(|index| format!("<li><a href=\"/m/{index}\">Menu entry {index}</a></li>"))
            .collect();
        format!(
            "<html><body><header><nav><ul>{nav}</ul></nav></header>\
             <main><article><h1>Prompt caching</h1>\
             <p>Caching reuses the longest matching prefix of a prompt between requests.</p>\
             </article></main><footer>Footer legal text</footer></body></html>"
        )
    }

    #[test]
    fn main_content_leads_and_the_dropped_bytes_add_up_to_the_raw_page() {
        let page = nav_page();
        let trimmed = extract(&page, false);
        let raw = extract(&page, true);
        assert!(trimmed.markdown.starts_with("# Prompt caching"));
        assert!(!trimmed.markdown.contains("Menu entry"));
        assert!(raw.markdown.contains("Menu entry 0") && raw.markdown.contains("Footer legal"));
        assert_eq!(raw.dropped_bytes, 0);
        assert_eq!(
            trimmed.dropped_bytes + trimmed.markdown.len(),
            raw.markdown.len()
        );
        assert!(trimmed.dropped_bytes > 5_000);
    }

    #[test]
    fn a_role_main_element_and_a_lone_article_are_content_roots() {
        let body = "Body sentence of the real page. ".repeat(4);
        let role = format!(
            "<body><nav>Site menu</nav><div role=\"main\"><h1>Role page</h1><p>{body}</p></div></body>"
        );
        assert!(extract(&role, false).markdown.starts_with("# Role page"));
        let article = format!(
            "<body><nav>Site menu</nav><article><h1>Article page</h1><p>{body}</p></article></body>"
        );
        let converted = extract(&article, false);
        assert!(converted.markdown.starts_with("# Article page"));
        assert!(!converted.markdown.contains("Site menu"));
    }

    #[test]
    fn without_a_content_root_nav_aside_and_footer_are_dropped() {
        let page = format!(
            "<body><nav>Site menu</nav><aside>Sidebar promo</aside>\
             <div><h1>Plain</h1><p>{}</p></div><footer>Copyright line</footer></body>",
            "Plain page sentence. ".repeat(6)
        );
        let converted = extract(&page, false);
        assert!(converted.markdown.starts_with("# Plain"));
        assert!(
            !converted.markdown.contains("Site menu")
                && !converted.markdown.contains("Sidebar promo")
                && !converted.markdown.contains("Copyright line")
        );
        assert!(converted.dropped_bytes > 0);
    }

    #[test]
    fn a_tiny_extraction_falls_back_to_the_whole_page() {
        let page = format!(
            "<body><main>ok</main><div><h1>Real content</h1><p>{}</p></div></body>",
            "Content outside the main element. ".repeat(4)
        );
        let converted = extract(&page, false);
        assert!(converted.markdown.contains("Real content"));
        assert_eq!(converted.dropped_bytes, 0);
    }

    #[test]
    fn a_stop_requested_first_ends_the_conversion_unstarted() {
        let error = extract_html("<p>x</p>", false, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error, CONVERSION_CANCELLED);
    }

    #[test]
    fn a_page_nested_past_the_depth_limit_is_refused() {
        let deep = format!(
            "{}x{}",
            "<div>".repeat(MAX_DOM_DEPTH + 10),
            "</div>".repeat(MAX_DOM_DEPTH + 10)
        );
        let error = extract_html(&deep, false, &AtomicBool::new(false)).unwrap_err();
        assert!(error.contains("nested more than"), "{error}");
    }
}
