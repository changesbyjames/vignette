//! Where a show is served: the URLs a target derives from the setup's `serve`.

/// `serve.frames?frame=…&source=…&stream=…`, and `&v=<build>`, as `frameUrl` in
/// `target/plugins.ts` builds it.
pub fn frame_url(
    serve: &crate::stream::Serve,
    frame: &str,
    source_id: &str,
    build: Option<&str>,
) -> Result<String, String> {
    let (Some(frames), Some(stream)) = (&serve.frames, &serve.stream) else {
        return Err(format!("MISSING_SERVE: frame \"{frame}\" needs serve.frames and serve.stream in the setup."));
    };
    let mut own = url::Url::parse(stream).map_err(|error| error.to_string())?;
    set_param(&mut own, "source", source_id);
    let mut url = url::Url::parse(frames).map_err(|error| error.to_string())?;
    set_param(&mut url, "frame", frame);
    set_param(&mut url, "source", source_id);
    set_param(&mut url, "stream", own.as_str());
    if let Some(build) = build {
        set_param(&mut url, "v", build);
    }
    Ok(url.to_string())
}

/// `URLSearchParams.set`: replaces every value of `key` with one, in place of the first.
fn set_param(url: &mut url::Url, key: &str, value: &str) {
    let pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let mut replaced = false;
    let mut next: Vec<(String, String)> = Vec::new();
    for (k, v) in pairs {
        if k == key {
            if !replaced {
                next.push((k, value.to_owned()));
                replaced = true;
            }
        } else {
            next.push((k, v));
        }
    }
    if !replaced {
        next.push((key.to_owned(), value.to_owned()));
    }
    url.query_pairs_mut().clear().extend_pairs(next);
}
