use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tracing::info;

use crate::proto::CatalogModel;
use futures::TryStreamExt;

/// Download and verify a model artifact, mirroring the macOS downloader:
/// the artifact keeps its remote filename (so `.gguf` files stay `.gguf`),
/// `weights.bin` is maintained as a legacy symlink, the SHA256 is computed
/// while streaming, and `progress` is invoked with a 0..=1 fraction.
pub async fn download_model(
    m: &CatalogModel,
    base: &std::path::Path,
    mut progress: impl FnMut(f64),
) -> Result<std::path::PathBuf, anyhow::Error> {
    let dir = base.join(&m.id);
    let sp = dir.join("sha256");
    if sp.exists()
        && std::fs::read_to_string(&sp)
            .ok()
            .map(|s| s.trim().to_string())
            == Some(m.sha256.clone())
    {
        info!("{} already verified", m.id);
        progress(1.0);
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir)?;
    ensure_disk_space(&dir, m.size_bytes)?;

    let filename = remote_filename(&m.download_url);
    let ap = dir.join(&filename);
    let pp = dir.join(format!("{filename}.partial"));
    let _ = std::fs::remove_file(&pp);

    let resp = reqwest::Client::builder()
        .build()?
        .get(&m.download_url)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("HTTP {}", resp.status()));
    }
    info!("dl {} {} bytes", m.id, m.size_bytes);

    let mut f = tokio::io::BufWriter::new(tokio::fs::File::create(&pp).await?);
    let mut st = resp.bytes_stream();
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    loop {
        let ch = match st.try_next().await {
            Ok(Some(ch)) => ch,
            Ok(None) => break,
            Err(e) => {
                let _ = std::fs::remove_file(&pp);
                return Err(e.into());
            }
        };
        if let Err(e) = f.write_all(&ch).await {
            let _ = std::fs::remove_file(&pp);
            return Err(e.into());
        }
        hasher.update(&ch);
        written += ch.len() as u64;
        if m.size_bytes > 0 {
            progress((written as f64 / m.size_bytes as f64).min(1.0));
        }
    }
    if let Err(e) = f.flush().await {
        let _ = std::fs::remove_file(&pp);
        return Err(e.into());
    }

    let hash: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if hash.to_lowercase() != m.sha256.to_lowercase() {
        std::fs::remove_file(&pp).ok();
        return Err(anyhow::anyhow!("sha256 mismatch {} != {}", m.sha256, hash));
    }
    std::fs::remove_file(&ap).ok();
    std::fs::rename(&pp, &ap)?;
    if filename != "weights.bin" {
        let legacy = dir.join("weights.bin");
        let _ = std::fs::remove_file(&legacy);
        let _ = std::os::unix::fs::symlink(&ap, &legacy);
    }
    std::fs::write(&sp, &m.sha256)?;
    progress(1.0);
    info!("{} verified", m.id);
    Ok(dir)
}

/// The artifact filename derived from the download URL, defaulting to the
/// legacy `weights.bin` when the URL has no usable last path component.
fn remote_filename(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back().map(|v| v.to_string()))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "weights.bin".into())
}

fn ensure_disk_space(dir: &std::path::Path, required_bytes: u64) -> Result<(), anyhow::Error> {
    let available = fs2::available_space(dir)?;
    let headroom = 64 * 1024 * 1024;
    if available < required_bytes + headroom {
        return Err(anyhow::anyhow!(
            "insufficient disk space: need {} bytes + headroom, have {} bytes",
            required_bytes,
            available
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Backend;
    use tokio::io::AsyncReadExt;

    /// Serve `body` once over plain HTTP on 127.0.0.1 and return the URL.
    async fn serve_once(body: &'static [u8], path: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
            sock.shutdown().await.ok();
        });
        format!("http://{addr}/{path}")
    }

    fn model(url: String, sha256: &str, size: u64) -> CatalogModel {
        CatalogModel {
            id: "test-model".into(),
            display_name: "Test".into(),
            download_url: url,
            sha256: sha256.into(),
            size_bytes: size,
            context_length: 4096,
            params_billions: 1.0,
            backend: Backend::LlamaCpp,
        }
    }

    fn sha_hex(b: &[u8]) -> String {
        Sha256::digest(b)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    }

    fn tmpdir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("jw-node-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn filename_from_url() {
        assert_eq!(
            remote_filename("https://h/x/resolve/main/model-q4.gguf?download=1"),
            "model-q4.gguf"
        );
        assert_eq!(remote_filename("https://h/"), "weights.bin");
        assert_eq!(remote_filename("not a url"), "weights.bin");
    }

    #[tokio::test]
    async fn downloads_and_verifies_sha256() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        const BODY: &[u8] = b"GGUF fake model bytes";
        let url = serve_once(BODY, "m.gguf").await;
        let base = tmpdir();
        let m = model(url, &sha_hex(BODY).to_uppercase(), BODY.len() as u64);

        let mut last = 0.0;
        let dir = download_model(&m, &base, |f| last = f).await.unwrap();
        assert_eq!(last, 1.0);
        assert_eq!(std::fs::read(dir.join("m.gguf")).unwrap(), BODY);
        assert!(!dir.join("m.gguf.partial").exists());
        assert!(dir.join("weights.bin").exists(), "legacy symlink");

        // Second call is a no-op because the sha256 marker matches.
        let again = download_model(&m, &base, |_| {}).await.unwrap();
        assert_eq!(again, dir);
        std::fs::remove_dir_all(base).ok();
    }

    #[tokio::test]
    async fn rejects_sha256_mismatch_and_cleans_up() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        const BODY: &[u8] = b"tampered";
        let url = serve_once(BODY, "m.gguf").await;
        let base = tmpdir();
        let m = model(url, &"0".repeat(64), BODY.len() as u64);

        let err = download_model(&m, &base, |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");
        let dir = base.join("test-model");
        assert!(!dir.join("m.gguf").exists());
        assert!(!dir.join("m.gguf.partial").exists());
        assert!(!dir.join("sha256").exists());
        std::fs::remove_dir_all(base).ok();
    }
}
