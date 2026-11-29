pub fn operators(url: &str) -> opendal::Result<(opendal::Operator, opendal::Operator)> {
    opendal_http_transport_reqwest::install_default();
    Ok((
        opendal::Operator::new(opendal::services::Webdav::default().endpoint(url))?,
        opendal::Operator::new(opendal::services::Fs::default().root("/sdcard/Documents"))?,
    ))
}
