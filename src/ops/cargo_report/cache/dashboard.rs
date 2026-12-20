//! Self-contained HTML view of the cache report.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cargo_util::Sha256;

use crate::CargoResult;

pub(super) fn render(report: &impl serde::Serialize) -> CargoResult<String> {
    // HTML parses script end tags even in non-executable JSON data blocks.
    let data = serde_json::to_string(report)?.replace('<', "\\u003c");
    // The HTML parser normalizes line endings before checking the policy.
    let script = include_str!("dashboard.js").replace("\r\n", "\n");
    let style = include_str!("dashboard.css").replace("\r\n", "\n");
    let digest = |text: &str| STANDARD.encode(Sha256::new().update(text.as_bytes()).finish());
    let script_hash = digest(&script);
    let style_hash = digest(&style);
    Ok(format!(
        include_str!("dashboard.html"),
        data = data,
        script = script,
        style = style,
        script_hash = script_hash,
        style_hash = style_hash
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_data_cannot_close_or_change_the_script_block() {
        let input = "</ScRiPt><img src=x><!--<script>&\"\u{2028}";
        let html = render(&input).unwrap();
        let (_, data) = html
            .split_once(r#"<script type="application/json" id="report">"#)
            .unwrap();
        let (json, _) = data.split_once("</script>").unwrap();
        assert!(!json.contains('<'));
        assert_eq!(serde_json::from_str::<String>(json).unwrap(), input);
    }

    #[test]
    fn policy_allows_the_embedded_assets_by_hash() {
        let html = render(&()).unwrap();
        for (tag, directive) in [("style", "style-src"), ("script", "script-src")] {
            let (_, rest) = html.split_once(&format!("<{tag}>")).unwrap();
            let (asset, _) = rest.split_once(&format!("</{tag}>")).unwrap();
            let hash = STANDARD.encode(Sha256::new().update(asset.as_bytes()).finish());
            assert!(html.contains(&format!("{directive} 'sha256-{hash}'")));
        }
    }
}
