#[tokio::main]
async fn main() {
    let url = std::env::args().nth(1).unwrap_or_else(|| "https://example.com".into());
    // What the apps already do: a request with ureq.
    let body = ureq::get(&url).call().map(|r| r.status().as_u16());
    println!("ureq: {body:?}");
    #[cfg(feature = "opendal")]
    {
        opendal_http_transport_reqwest::install_default();
        let dav = opendal::Operator::new(opendal::services::Webdav::default().endpoint(&url)).unwrap();
        println!("webdav: {:?}", dav.stat("/x").await.map(|m| m.content_length()));
        let fs = opendal::Operator::new(opendal::services::Fs::default().root(".")).unwrap();
        println!("fs: {:?}", fs.list("/").await.map(|l| l.len()));
    }
}
