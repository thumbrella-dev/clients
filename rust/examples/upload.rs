use thumbrella_client::{Client, UploadSource};

#[tokio::main]
async fn main() -> Result<(), thumbrella_client::Error> {
    let path = std::env::args().nth(1).expect("usage: cargo run --example upload -- <file>");
    let client = Client::new(None);
    let result = client.thumb(UploadSource::path(path)).await?;
    println!("{} {} bytes", result.status, result.media.thumbnail.len());
    Ok(())
}
