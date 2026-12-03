pub fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    if path == "/" {
        return Some((
            "text/html; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/web/index.html")),
        ));
    }
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_the_page_and_its_linked_assets() {
        let (mime, index) = asset("/").unwrap();
        assert!(mime.starts_with("text/html"));
        let html = str::from_utf8(index).unwrap();
        let paths: Vec<_> = html
            .split('"')
            .filter(|s| s.starts_with("/assets/"))
            .collect();
        assert_eq!(paths.len(), 2);
        let (mime, js) = asset(paths.iter().find(|s| s.ends_with(".js")).unwrap()).unwrap();
        assert!(mime.starts_with("text/javascript") && !js.is_empty());
        let (mime, css) = asset(paths.iter().find(|s| s.ends_with(".css")).unwrap()).unwrap();
        assert!(mime.starts_with("text/css"));
        let css = str::from_utf8(css).unwrap();
        let font = css
            .split("url(")
            .nth(1)
            .unwrap()
            .split(')')
            .next()
            .unwrap()
            .trim_matches('"');
        let (mime, font) = asset(font).unwrap();
        assert_eq!(mime, "font/ttf");
        assert!(!font.is_empty());
        assert!(asset("/assets/missing.js").is_none());
        assert!(asset("/assets/../index.html").is_none());
    }
}
