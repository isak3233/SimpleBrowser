use std::time::Duration;

use sb_twitch::media_playlist::{Content, EdgeReport, ParseError, parse_media_playlist};

const LIVE: &str = "#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:4762
#EXT-X-PROGRAM-DATE-TIME:2024-02-29T23:59:58.500Z
#EXTINF:2.000,live
one.ts
#EXTINF:1.75,live
two.ts
#EXT-X-TWITCH-PREFETCH:three.ts
";

const POD: &str = "#EXTM3U
#EXT-X-MEDIA-SEQUENCE:99
#EXT-X-PROGRAM-DATE-TIME:2025-01-02T03:04:00Z
#EXTINF:2,live
zero.ts
#EXT-X-DATERANGE:ID=\"pod-1\",CLASS=\"twitch-stitched-ad\",START-DATE=\"2025-01-02T04:04:02+01:00\",DURATION=4,X-TV-TWITCH-AD-ROLL-TYPE=\"MIDROLL\",X-TV-TWITCH-AD-POD-LENGTH=2,X-TV-TWITCH-AD-POD-POSITION=0
#EXTINF:2,live
one.ts
#EXTINF:2,Amazon
two.ts
#EXT-X-DATERANGE:ID=\"pod-2\",CLASS=\"twitch-stitched-ad\",START-DATE=\"2025-01-02T03:04:06Z\",X-TV-TWITCH-AD-POD-POSITION=1
#EXTINF:2,
three.ts
#EXT-X-DATERANGE:ID=\"pod-2\",END-DATE=\"2025-01-02T03:04:08Z\"
";

#[test]
fn live_rollover_and_unlabelled_prefetch() {
    let p = parse_media_playlist(LIVE).unwrap();
    assert_eq!(p.media_sequence, 4762);
    assert_eq!(p.target_duration, Some(Duration::from_secs(2)));
    assert!(!p.end_list);
    assert_eq!(p.segments[0].program_date_time, Some(1_709_251_198_500));
    assert_eq!(p.segments[1].duration, Some(Duration::from_millis(1750)));
    let prefetch = &p.segments[2];
    assert!(prefetch.prefetch);
    assert_eq!(prefetch.uri, "three.ts");
    assert_eq!(prefetch.program_date_time, Some(1_709_251_202_250));
    assert_eq!(prefetch.content, Content::Unknown);
    assert_eq!(
        p.report(),
        EdgeReport {
            edge: Content::Live,
            clean_before_ad: None,
            trailing_clean_segments: 2
        }
    );
}

#[test]
fn midroll_pod_then_live_tail_in_same_window() {
    let p = parse_media_playlist(POD).unwrap();
    assert_eq!(
        p.report(),
        EdgeReport {
            edge: Content::Ad,
            clean_before_ad: Some(Duration::from_secs(2)),
            trailing_clean_segments: 0
        }
    );
    assert_eq!(
        p.segments.iter().map(|s| s.content).collect::<Vec<_>>(),
        [Content::Live, Content::Ad, Content::Ad, Content::Ad]
    );
    assert_eq!(p.date_ranges.len(), 2);
    let first = &p.date_ranges[0];
    assert_eq!(first.id.as_deref(), Some("pod-1"));
    assert_eq!(first.ad_attributes["X-TV-TWITCH-AD-ROLL-TYPE"], "MIDROLL");
    assert_eq!(first.ad_attributes["X-TV-TWITCH-AD-POD-LENGTH"], "2");
    assert_eq!(
        p.date_ranges[1].ad_attributes["X-TV-TWITCH-AD-POD-POSITION"],
        "1"
    );
    let ended = format!("{POD}#EXTINF:2,live\nfour.ts\n#EXT-X-ENDLIST");
    let p = parse_media_playlist(&ended).unwrap();
    assert!(p.end_list);
    assert_eq!(p.report().edge, Content::Live);
    assert_eq!(p.report().trailing_clean_segments, 1);
}

#[test]
fn preroll_without_titles_and_ad_marked_prefetch() {
    let text = "#EXTM3U
#EXT-X-DATERANGE:CLASS=\"twitch-stitched-ad\",DURATION=4,X-TV-TWITCH-AD-ROLL-TYPE=\"PREROLL\"
#EXTINF:2,
a
#EXT-X-TWITCH-PREFETCH:b";
    let p = parse_media_playlist(text).unwrap();
    assert!(p.segments.iter().all(|s| s.content == Content::Ad));
    assert_eq!(p.report().clean_before_ad, Some(Duration::ZERO));
    let text = format!("{LIVE}#EXTINF:2,stitched, title\n#EXT-X-TWITCH-PREFETCH:next");
    let p = parse_media_playlist(&text).unwrap();
    assert_eq!(p.report().edge, Content::Ad);
    assert_eq!(p.segments.last().unwrap().title, "stitched, title");
}

#[test]
fn infers_time_backwards_but_respects_discontinuities_and_other_classes() {
    let p = parse_media_playlist(
        "#EXTM3U
#EXTINF:2,live
old
#EXT-X-DISCONTINUITY
#EXT-X-DATERANGE:CLASS=\"other\",START-DATE=\"1970-01-01T00:00:00Z\",DURATION=30
#EXTINF:2,live
first
#EXT-X-PROGRAM-DATE-TIME:1969-12-31T23:00:02.12345-01:00
#EXTINF:2,live
second",
    )
    .unwrap();
    assert_eq!(p.segments[0].program_date_time, None);
    assert_eq!(p.segments[1].program_date_time, Some(123));
    assert_eq!(p.report().trailing_clean_segments, 3);
}

#[test]
fn broken_and_oversize_snapshots_never_certify_a_clean_edge() {
    for bad in [
        "",
        "<html>error</html>",
        "#EXTM3U\n#EXTINF:2,live",
        "#EXTM3U\norphan",
        "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:18446744073709551616",
    ] {
        assert_eq!(
            parse_media_playlist(bad).unwrap_err(),
            ParseError::InvalidPlaylist
        );
    }
    let items = "#EXTINF:2,live\na\n".repeat(513);
    let ranges = "#EXT-X-DATERANGE:CLASS=a\n".repeat(65);
    for huge in [items, ranges, "x".repeat(16_385), "x".repeat(262_145)] {
        assert_eq!(
            parse_media_playlist(&format!("#EXTM3U\n{huge}")).unwrap_err(),
            ParseError::LimitExceeded
        );
    }
    for date in [
        "åååå",
        "2024-02-31T00:00:02Z",
        "2024-00-01T00:00:02Z",
        "2024-13-01T00:00:02Z",
        "2024-12-31T12:23:02.999+12:99",
        "2024-02-29T00:00:02.Z",
    ] {
        let text = format!("#EXTM3U\n#EXT-X-PROGRAM-DATE-TIME:{date}\n#EXTINF:NaN,\na");
        let p = parse_media_playlist(&text).unwrap();
        assert_eq!(p.segments[0].program_date_time, None);
        assert_eq!(p.segments[0].duration, None);
        assert_eq!(p.report().edge, Content::Unknown);
    }
}

#[test]
fn detects_ad_daterange_without_class_via_attributes_or_id() {
    let by_attr = "#EXTM3U
#EXT-X-DATERANGE:ID=\"custom-1\",DURATION=4,X-TV-TWITCH-AD-ROLL-TYPE=\"MIDROLL\"
#EXTINF:2,live
a.ts";
    let p = parse_media_playlist(by_attr).unwrap();
    assert!(p.has_any_ad());
    assert_eq!(p.report().edge, Content::Ad);

    let by_id = "#EXTM3U
#EXT-X-DATERANGE:ID=\"stitched-ad-99\",DURATION=4
#EXTINF:2,live
a.ts";
    let p2 = parse_media_playlist(by_id).unwrap();
    assert!(p2.has_any_ad());
    assert_eq!(p2.report().edge, Content::Ad);
}

#[test]
fn debug_hides_all_remote_text() {
    let text = "#EXTM3U\n#EXT-X-DATERANGE:ID=SECRET,CLASS=SECRET,X-TV-TWITCH-AD-A=SECRET\n#EXTINF:2,SECRET\nhttps://SECRET";
    let debug = format!("{:?}", parse_media_playlist(text).unwrap());
    assert!(!debug.contains("SECRET"));
    assert!(!debug.contains("https://"));
}
