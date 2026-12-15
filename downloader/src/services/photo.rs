use std::{io, net::IpAddr, path::Path, sync::Arc};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::CONTENT_TYPE,
    redirect::Policy,
    Client,
};
use tokio::{fs::File, io::AsyncWriteExt as _, net::lookup_host};
use url::{Host, Url};

use crate::entities::is_photo_extension;

const MAX_REDIRECTS: usize = 5;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DownloadErrorKind {
    #[error("Photo URL must have a public HTTP or HTTPS destination and no credentials")]
    InvalidUrl,
    #[error("Photo URL did not return an image with a supported content type")]
    UnsupportedContentType,
    #[error("Photo exceeds the download size limit")]
    TooLarge,
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    #[error("Photo request failed: {0}")]
    Http(reqwest::Error),
}

impl From<reqwest::Error> for DownloadErrorKind {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

pub(crate) async fn download(url: &Url, path: &Path, max_file_size: u64) -> Result<String, DownloadErrorKind> {
    if !allowed_url(url) {
        return Err(DownloadErrorKind::InvalidUrl);
    }

    // Keep DNS resolution under this client's control, including for redirects.
    let client = Client::builder()
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS || !allowed_url(attempt.url()) {
                attempt.error("Too many redirects or a non-public photo redirect")
            } else {
                attempt.follow()
            }
        }))
        .build()?;
    download_with_client(&client, url, path, max_file_size).await
}

async fn download_with_client(client: &Client, url: &Url, path: &Path, max_file_size: u64) -> Result<String, DownloadErrorKind> {
    let mut response = client.get(url.clone()).send().await?.error_for_status()?;
    if response.content_length().is_some_and(|size| size > max_file_size) {
        return Err(DownloadErrorKind::TooLarge);
    }

    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let mime = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let extension = match mime.as_str() {
        "image/jpeg" => "jpg",
        "image/x-ms-bmp" => "bmp",
        "image/svg+xml" => "svg",
        mime => mime
            .strip_prefix("image/")
            .filter(|ext| is_photo_extension(ext))
            .ok_or(DownloadErrorKind::UnsupportedContentType)?,
    };

    let mut file = File::create(path).await?;
    let mut remaining = max_file_size;
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining.checked_sub(chunk.len() as u64).ok_or(DownloadErrorKind::TooLarge)?;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(extension.to_owned())
}

fn allowed_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.host() {
        Some(Host::Domain(_)) => true,
        Some(Host::Ipv4(ip)) => public_ip(ip.into()),
        Some(Host::Ipv6(ip)) => public_ip(ip.into()),
        None => false,
    }
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs: Vec<_> = lookup_host((name.as_str(), 0)).await?.filter(|addr| public_ip(addr.ip())).collect();
            if addrs.is_empty() {
                return Err(io::Error::other("Photo host has no public address").into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !matches!(
                    (a, b, c),
                    (0 | 224..=255, _, _) | (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18 | 19, _)
                )
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return public_ip(ip.into());
            }
            let [a, b, ..] = ip.segments();
            matches!(a, 0x2000..=0x3ffe) && !matches!((a, b), (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn direct_photo_download_keeps_the_bytes_and_enforces_the_size_limit() {
        let image = b"\xff\xd8synthetic JPEG\xff\xd9";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/image", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                assert!(socket.read(&mut request).await.unwrap() > 0);
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    image.len()
                );
                let mut response = headers.into_bytes();
                response.extend_from_slice(image);
                socket.write_all(&response).await.unwrap();
            }
        });
        let dir = tempdir().unwrap();
        let path = dir.path().join("photo");
        let client = Client::builder().no_proxy().build().unwrap();

        assert!(matches!(download(&url, &path, 1024).await, Err(DownloadErrorKind::InvalidUrl)));
        assert_eq!(download_with_client(&client, &url, &path, 1024).await.unwrap(), "jpg");
        assert_eq!(tokio::fs::read(&path).await.unwrap(), image);
        assert!(matches!(
            download_with_client(&client, &url, &path, 1).await,
            Err(DownloadErrorKind::TooLarge)
        ));
        server.await.unwrap();
    }
}
