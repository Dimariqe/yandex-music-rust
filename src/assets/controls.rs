use slint::Image;

pub(super) fn image(id: &str) -> Option<Image> {
    let name = match id.rsplit_once('_') {
        Some((base, "xxxs" | "xxs" | "xs" | "m" | "l" | "xl")) => base,
        _ => id,
    };
    let (path, solid) = match name {
        "play" => ("M6 4Q6 2 8 3L21 11Q22.5 12 21 13L8 21Q6 22 6 20Z", true),
        "pause" => ("M5 4Q5 3 6 3H9Q10 3 10 4V20Q10 21 9 21H6Q5 21 5 20ZM14 4Q14 3 15 3H18Q19 3 19 4V20Q19 21 18 21H15Q14 21 14 20Z", true),
        "play_filled" => ("M12 .5a11.5 11.5 0 1 1 0 23a11.5 11.5 0 1 1 0-23M9 7.3Q9 6.2 10 6.8L17.6 11.4Q18.6 12 17.6 12.6L10 17.2Q9 17.8 9 16.7Z", true),
        "pause_filled" => ("M12 .5a11.5 11.5 0 1 1 0 23a11.5 11.5 0 1 1 0-23M8 7H11V17H8ZM13 7H16V17H13Z", true),
        "next" => ("M4 4Q4 2 6 3L18 11V4Q18 3 19 3H20Q21 3 21 4V20Q21 21 20 21H19Q18 21 18 20V13L6 21Q4 22 4 20Z", true),
        "previous" => ("M20 4Q20 2 18 3L6 11V4Q6 3 5 3H4Q3 3 3 4V20Q3 21 4 21H5Q6 21 6 20V13L18 21Q20 22 20 20Z", true),
        "volume" => ("M3 9H7L12 4V20L7 15H3ZM16 8Q20 12 16 16M19 5Q26 12 19 19", false),
        "volumeOff" => ("M3 9H7L12 4V20L7 15H3ZM16 9L22 15M22 9L16 15", false),
        "repeat" => ("M3 12V10Q3 6 7 6H21L18 3M21 6L18 9M21 12V14Q21 18 17 18H3L6 21M3 18L6 15", false),
        "repeat_one" => ("M3 12V10Q3 6 7 6H21L18 3M21 6L18 9M21 12V14Q21 18 17 18H3L6 21M3 18L6 15M11 10L13 9V15", false),
        "shuffle" => ("M2 6H5C11 6 12 18 18 18H22M19 15L22 18L19 21M2 18H5Q7 18 9 15M14 9Q16 6 18 6H22M19 3L22 6L19 9", false),
        "settings" => ("M3 6H12M18 6H21M15 3A3 3 0 1 1 15 9A3 3 0 1 1 15 3M3 17H6M12 17H21M9 14A3 3 0 1 1 9 20A3 3 0 1 1 9 14", false),
        "playQueue" => ("M3 5H21M3 11H13M3 17H11M16 12L22 16L16 20Z", false),
        "playNext" => ("M3 5H13M3 10H9M3 15H8M13 11L19 15L13 19ZM22 11V19", false),
        "playLast" => ("M3 5H16M3 10H16M3 15H8M12 16H22M17 11V21", false),
        "download" => ("M12 3V15M6 9L12 15L18 9M3 16V20Q3 21 4 21H20Q21 21 21 20V16", false),
        "upload" => ("M12 15V3M6 9L12 3L18 9M3 16V20Q3 21 4 21H20Q21 21 21 20V16", false),
        "folder" => ("M2 6Q2 4 4 4H9L12 7H20Q22 7 22 9V18Q22 20 20 20H4Q2 20 2 18ZM3 10H21", false),
        "fullscreen" => ("M3 9V3H9M15 3H21V9M21 15V21H15M9 21H3V15", false),
        "more" => ("M5 10a2 2 0 1 1 0 4a2 2 0 1 1 0-4M12 10a2 2 0 1 1 0 4a2 2 0 1 1 0-4M19 10a2 2 0 1 1 0 4a2 2 0 1 1 0-4", true),
        "navigationSearch" | "search" => ("M10.5 3a7.5 7.5 0 1 1 0 15a7.5 7.5 0 1 1 0-15M16 16L21 21", false),
        "close" => ("M5 5L19 19M19 5L5 19", false),
        "check" => ("M4 12L9 17L20 6", false),
        "arrowLeft" => ("M15 5L8 12L15 19", false),
        "arrowRight" => ("M9 5L16 12L9 19", false),
        "arrowDown" => ("M5 9L12 16L19 9", false),
        "add" | "plus" => ("M12 4V20M4 12H20", false),
        "note" => ("M9 17V6L21 3V15M9 17a3.5 3 0 1 0-7 0a3.5 3 0 1 0 7 0M21 15a3.5 3 0 1 0-7 0a3.5 3 0 1 0 7 0", false),
        "pin" | "pin_filled" => ("M8 3H16L15 10L19 14H5L9 10ZM12 14V22", false),
        "unpin" => ("M10 3H16L15 9M8 11L5 14H13M12 14V21M3 3L21 21", false),
        "navigationMyVibe" | "vibe" => ("M2 10V14M6 6V18M10 3V21M14 8V16M18 5V19M22 10V14", false),
        "navigationCollection" | "navigationCollection_selected" => ("M3 5V20M8 5V20M13 4L20 3L22 18L15 19Z", false),
        "navigationForYouAndTrends" | "navigationForYouAndTrends_selected" => ("M4 20V11M10 20V4M16 20V8M22 20V2", false),
        "navigationConcerts" | "navigationConcerts_selected" => ("M2 6H22V10A2 2 0 1 0 22 14V18H2V14A2 2 0 1 0 2 10ZM15 6V8M15 11V13M15 16V18", false),
        "navigationNonMusic" | "navigationNonMusic_selected" => ("M12 7Q8 4 2 5V18Q7 17 12 20Q17 17 22 18V5Q16 4 12 7V20", false),
        "like" | "liked" | "likeVariant" => ("M12 21C9 18 2 14 2 9C2 3 9 2 12 7C15 2 22 3 22 9C22 14 15 18 12 21Z", name == "liked"),
        "dislike" => ("M5 5Q2 6 2 9C2 14 9 18 12 21L16 17M10 5L12 7C15 2 22 3 22 9Q22 12 19 14M3 3L21 21", false),
        "syncLyrics" | "lyrics" => ("M3 5H21V17H10L5 21V17H3ZM7 9H17M7 13H14", false),
        "addToPlaylist" => ("M3 5H17M3 10H14M3 15H10M14 16H22M18 12V20", false),
        "edit" | "pencil" => ("M4 16L17 3L21 7L8 20L3 21ZM14 6L18 10", false),
        "bucket" => ("M3 6H21M9 5V3H15V5M5 6L6 21H18L19 6M10 10V17M14 10V17", false),
        "info" => ("M12 2a10 10 0 1 1 0 20a10 10 0 1 1 0-20M12 11V17M12 7V7.5", false),
        "complain" | "exclamation" => ("M12 2a10 10 0 1 1 0 20a10 10 0 1 1 0-20M12 7V13M12 17V17.5", false),
        "share" => ("M12 14V3M8 7L12 3L16 7M7 10H4V21H20V10H17", false),
        "link" | "link_rounded" => ("M9 8L13 4C18-1 25 6 20 11L16 15M15 16L11 20C6 25-1 18 4 13L8 9M8 16L16 8", false),
        "code" => ("M7 6L2 12L7 18M17 6L22 12L17 18M14 4L10 20", false),
        "artist" => ("M12 3a4 4 0 1 1 0 8a4 4 0 1 1 0-8M4 21C4 12 20 12 20 21", false),
        "users" => ("M9 4a4 4 0 1 1 0 8a4 4 0 1 1 0-8M2 21C2 13 16 13 16 21M16 5Q22 8 16 11M18 15Q22 16 22 21", false),
        "album" => ("M12 2a10 10 0 1 1 0 20a10 10 0 1 1 0-20M12 9a3 3 0 1 1 0 6a3 3 0 1 1 0-6", false),
        "explicit" => ("M3 3H21V21H3ZM16 7H9V17H16M9 12H15", false),
        "trailer" => ("M3 4H21V20H3ZM10 8L16 12L10 16Z", false),
        "crown" => ("M3 7L8 11L12 4L16 11L21 7L19 18H5Z", false),
        "history" => ("M3 10A9 9 0 1 1 5 18M3 5V10H8M12 7V12L16 14", false),
        "chartUp" => ("M5 15L12 8L19 15Z", true),
        "chartDown" => ("M5 9L12 16L19 9Z", true),
        "chartNew" => ("M12 4L14 10L20 12L14 14L12 20L10 14L4 12L10 10Z", true),
        "chartSame" => ("M5 12H19", false),
        "ruble" => ("M8 21V4H14A4 4 0 1 1 14 12H5M5 16H15", false),
        _ => return None,
    };
    let ink = if solid {
        r##"fill="#fff" fill-rule="evenodd""##
    } else {
        r##"fill="none" stroke="#fff" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round""##
    };
    let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path {ink} d="{path}"/></svg>"#);
    Image::load_from_svg_data(svg.as_bytes()).ok()
}
