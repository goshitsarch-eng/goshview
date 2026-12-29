use super::*;

fn offered(types: &[&str]) -> Vec<String> {
    types.iter().map(|&t| t.to_owned()).collect()
}

#[test]
fn picks_the_type_to_read() {
    let pick = |types: &[&str], preferred| {
        let types = offered(types);
        match choose(&types, preferred) {
            Choice::Secret => "secret".to_owned(),
            Choice::Take(ask, report) => format!("{ask} as {report}"),
            Choice::Other => "other".to_owned(),
        }
    };
    let text = "text/plain;charset=utf-8";
    assert_eq!(
        pick(&["image/png", "text/html", "STRING", text], None),
        format!("{text} as {text}")
    );
    assert_eq!(
        pick(&["UTF8_STRING", "text/plain"], None),
        format!("text/plain as {text}")
    );
    assert_eq!(
        pick(&["image/png", "text/html"], None),
        "image/png as image/png"
    );
    assert_eq!(
        pick(&["image/png", "text/html"], Some("text/html")),
        "text/html as text/html"
    );
    assert_eq!(
        pick(&[text], Some("text/html")),
        format!("{text} as {text}")
    );
    assert_eq!(
        pick(&["text/uri-list"], None),
        format!("text/uri-list as {text}")
    );
    assert_eq!(pick(&["STRING"], None), format!("STRING as {text}"));
    // A picture is never passed off as text.
    assert_eq!(pick(&["image/jpeg"], None), "other");
    assert_eq!(pick(&[], None), "other");
    assert_eq!(pick(&[text, SECRET], None), "secret");
    assert_eq!(pick(&["image/png", SECRET], Some("image/png")), "secret");
}

#[test]
fn offers_text_under_every_name() {
    let names = |offers: &Offers| offers.iter().map(|(m, _)| m.clone()).collect::<Vec<_>>();
    assert_eq!(names(&offers_for("image/png", vec![1])), ["image/png"]);
    let text = offers_for("text/plain", b"hi".to_vec());
    assert_eq!(
        names(&text),
        [
            "text/plain",
            "text/plain;charset=utf-8",
            "TEXT",
            "STRING",
            "UTF8_STRING"
        ]
    );
    let html = offers_for("text/html", b"<b>hi</b>".to_vec());
    assert_eq!(html.len(), 6);
    assert!(html.iter().all(|(_, data)| &data[..] == b"<b>hi</b>"));
}

/// The test compositor has both protocols, so the older one has to be forced.
#[test]
#[ignore = "needs tools/headless.sh"]
fn works_over_wlr_data_control_too() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "refusing to run outside tools/headless.sh"
    );
    let (_, _, offered) = State::connect().unwrap();
    assert!(offered.ext.is_some() && offered.wlr.is_some());

    let older = Clipboard::connect(false).unwrap();
    let newer = Clipboard::new().unwrap();
    let text = |data: &[u8]| Contents::Data {
        mime: TEXT.into(),
        data: data.into(),
    };
    for (from, to, data) in [
        (&older, &newer, b"from wlr".as_slice()),
        (&newer, &older, b"from ext".as_slice()),
    ] {
        let seen = to.changes();
        from.write(TEXT, data.to_vec()).unwrap();
        assert!(to.wait_for_change(seen, Duration::from_secs(5)) > seen);
        assert_eq!(to.read(None).unwrap(), text(data));
        assert_eq!(from.read(None).unwrap(), text(data));
    }
}
