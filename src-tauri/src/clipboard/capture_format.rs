// Adapted from upstream 79a554a (#163); keep format policy independent of clipboard I/O.
pub(super) fn prefer_image(html: Option<&str>, has_rtf: bool, has_text: bool) -> bool {
    !has_rtf && !has_text && html.is_none_or(is_image_only_html)
}

fn is_image_only_html(html: &str) -> bool {
    const START: &str = "<!--StartFragment-->";
    const END: &str = "<!--EndFragment-->";
    let fragment = match (html.find(START), html.find(END)) {
        (Some(s), Some(e)) if s + START.len() <= e => &html[s + START.len()..e],
        _ => html,
    };

    let mut has_img = false;
    let mut rest = fragment;
    while let Some(lt) = rest.find('<') {
        if !rest[..lt].trim().is_empty() {
            return false;
        }
        let Some(gt) = rest[lt..].find('>') else {
            return false;
        };
        let tag = rest[lt + 1..lt + gt].trim_start();
        let name_len = tag
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tag.len());
        if tag[..name_len].eq_ignore_ascii_case("img") {
            has_img = true;
        }
        rest = &rest[lt + gt + 1..];
    }
    has_img && rest.trim().is_empty()
}
#[cfg(test)]
mod tests {
    use super::{is_image_only_html, prefer_image, is_pixpin};

    #[test]
    fn only_pixpin_executable_prefers_pixels_over_file_and_text_formats() {
        assert!(is_pixpin(r"C:\Tools\PixPin\PIXPin.exe"));
        assert!(!is_pixpin(r"C:\Windows\explorer.exe"));
        assert!(!is_pixpin(r"C:\PixPin\helper.exe"));
    }

    #[test]
    fn screenshot_pixels_win_but_missing_pixels_preserve_file_fallback() {
        use super::prefer_screenshot_then;
        assert_eq!(
            prefer_screenshot_then(true, || Some("pixels"), || Some("file")),
            Some("pixels")
        );
        assert_eq!(
            prefer_screenshot_then(true, || None, || Some("file")),
            Some("file")
        );
        assert_eq!(
            prefer_screenshot_then(
                false,
                || panic!("must not read pixels ahead of files"),
                || Some("file")
            ),
            Some("file")
        );
    }

    #[test]
    fn text_and_rtf_take_priority_over_bitmap_previews() {
        for html in [None, Some("<img src='x'>"), Some("<p>text</p>")] {
            assert!(!prefer_image(html, true, false));
            assert!(!prefer_image(html, false, true));
            assert!(!prefer_image(html, true, true));
        }
        assert!(prefer_image(None, false, false));
        assert!(prefer_image(Some("<img src='x'>"), false, false));
        assert!(!prefer_image(
            Some("<p>text</p><img src='x'>"),
            false,
            false
        ));
    }

    #[test]
    fn single_image_fragment() {
        let html = r#"<html><body><!--StartFragment--><img src="https://example.invalid/a.png" alt="image"><!--EndFragment--></body></html>"#;
        assert!(is_image_only_html(html));
    }

    #[test]
    fn image_without_fragment_markers() {
        assert!(is_image_only_html(
            r#"<html><body><img src="a.png"/></body></html>"#
        ));
        assert!(is_image_only_html(r#"<IMG SRC="a.png">"#));
    }

    #[test]
    fn image_wrapped_in_link() {
        let html = r#"<!--StartFragment--><a href="x"><img src="a.png"></a><!--EndFragment-->"#;
        assert!(is_image_only_html(html));
    }

    #[test]
    fn image_with_text_is_rich_text() {
        let html = r#"<html><body><!--StartFragment--><p>说明</p><img src="a.png"><!--EndFragment--></body></html>"#;
        assert!(!is_image_only_html(html));
        let trailing = r#"<!--StartFragment--><img src="a.png"> caption<!--EndFragment-->"#;
        assert!(!is_image_only_html(trailing));
    }

    #[test]
    fn text_only_or_empty_is_not_image() {
        assert!(!is_image_only_html(
            "<!--StartFragment--><b>hi</b><!--EndFragment-->"
        ));
        assert!(!is_image_only_html(
            "<!--StartFragment--><!--EndFragment-->"
        ));
        assert!(!is_image_only_html(""));
    }

    #[test]
    fn tag_names_starting_with_img_are_not_images() {
        assert!(!is_image_only_html(
            "<!--StartFragment--><imgx src=a><!--EndFragment-->"
        ));
    }

    #[test]
    fn unclosed_tag_is_not_image() {
        assert!(!is_image_only_html(r#"<img src="a.png""#));
    }
}
/// PixPin can publish a temporary file and text alongside the actual screenshot.
pub(crate) fn is_pixpin(exe_path: &str) -> bool {
    exe_path
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("pixpin.exe"))
}

pub(super) fn prefer_screenshot_then<T>(
    prefer_screenshot: bool,
    read_image: impl FnOnce() -> Option<T>,
    read_normal: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if prefer_screenshot {
        read_image().or_else(read_normal)
    } else {
        read_normal()
    }
}
