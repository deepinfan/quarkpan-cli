use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue, RANGE};
use serde::{Deserialize, Serialize};
use tokio::fs::{OpenOptions, create_dir_all};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};

const API_BASE: &str = "https://drive.quark.cn";
const PC_API_BASE: &str = "https://drive-pc.quark.cn";
const ORIGIN: &str = "https://pan.quark.cn";
const REFERER: &str = "https://pan.quark.cn/";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const QUARK_PC_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.56 Chrome/100.0.4896.160 Electron/18.3.5.12-a038f7b798 Safari/537.36 Channel/pckk_other_ch";

#[derive(Parser, Debug)]
#[command(name = "quack", version, about = "Quark drive CLI downloader")]
struct Cli {
    #[arg(long, env = "QUARK_COOKIE", hide_env_values = true)]
    cookie: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show how to obtain a valid login cookie.
    LoginGuide,
    /// Check whether the current cookie can access account info.
    CheckLogin,
    /// List files under a remote path. Root is "/".
    Ls {
        #[arg(default_value = "/")]
        path: String,
    },
    /// Download a file (or a directory with -r) by remote path, or a file by fid:xxxx.
    Download {
        target: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Recursively download if the target is a directory.
        #[arg(short = 'r', long)]
        recursive: bool,
        #[arg(long, default_value = "8388608")]
        chunk_size: u64,
    },
    /// Download a Quark share link. Folder shares are downloaded recursively.
    ShareDownload {
        share_url: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// File name or share-relative path to download from a folder share.
        #[arg(short = 'f', long)]
        file: Option<String>,
        /// Share extraction code. Also accepts ?pwd= in the share URL.
        #[arg(short, long)]
        password: Option<String>,
        #[arg(long, default_value = "8388608")]
        chunk_size: u64,
        /// Save share into this remote folder id before downloading.
        #[arg(long, default_value = "0")]
        save_dir_fid: String,
    },
}

#[derive(Clone)]
struct QuarkClient {
    http: reqwest::Client,
    cookie: String,
}

impl QuarkClient {
    fn new(cookie: String) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert("Origin", HeaderValue::from_static(ORIGIN));
        headers.insert("Referer", HeaderValue::from_static(REFERER));

        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(50))
            .pool_max_idle_per_host(8)
            .timeout(Duration::from_secs(300))
            .build()?;

        Ok(Self { http, cookie })
    }

    async fn list_page(&self, pdir_fid: &str, page: u32, size: u32) -> Result<FilesResponse> {
        let url = format!(
            "{API_BASE}/1/clouddrive/file/sort?pr=ucpro&fr=pc&pdir_fid={pdir_fid}&_page={page}&_size={size}&_fetch_total=1&_fetch_sub_dirs=0&_sort=file_type:asc,updated_at:desc,"
        );

        let response = self
            .http
            .get(url)
            .header(COOKIE, &self.cookie)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("list request failed: {status}: {}", compact_body(&body));
        }

        let res = response.json::<FilesResponse>().await?;

        if res.status != 200 {
            bail!("list failed: {} ({})", res.message, res.code);
        }

        Ok(res)
    }

    async fn account_info(&self) -> Result<AccountInfoResponse> {
        let response = self
            .http
            .get("https://pan.quark.cn/account/info?fr=pc&platform=pc")
            .header(COOKIE, &self.cookie)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "account info request failed: {status}: {}",
                compact_body(&body)
            );
        }

        let res = response.json::<AccountInfoResponse>().await?;
        if res.data.is_none() {
            bail!("login check failed: account info is empty");
        }
        Ok(res)
    }

    async fn list_all(&self, pdir_fid: &str) -> Result<Vec<QuarkFile>> {
        let mut page = 1;
        let size = 200;
        let mut out = Vec::new();

        loop {
            let res = self.list_page(pdir_fid, page, size).await?;
            let total = res.metadata.total as usize;
            out.extend(res.data.list);
            if out.len() >= total || total == 0 {
                break;
            }
            page += 1;
        }

        Ok(out)
    }

    async fn resolve_path(&self, path: &str) -> Result<QuarkFile> {
        if path == "/" || path.is_empty() {
            return Ok(QuarkFile::root());
        }

        let mut current = QuarkFile::root();
        for part in path.trim_matches('/').split('/') {
            if part.is_empty() {
                continue;
            }

            let entries = self.list_all(&current.fid).await?;
            current = entries
                .into_iter()
                .find(|file| file.file_name == part)
                .with_context(|| format!("remote path component not found: {part}"))?;
        }

        Ok(current)
    }

    async fn download_url(&self, fid: &str) -> Result<String> {
        match self.download_url_from(API_BASE, fid, USER_AGENT).await {
            Ok(url) => Ok(url),
            Err(first_err) => match self.download_url_pc(fid).await {
                Ok(url) => Ok(url),
                Err(_) => Err(first_err),
            },
        }
    }

    async fn download_url_pc(&self, fid: &str) -> Result<String> {
        match self.download_url_pc_with_agent(fid, USER_AGENT).await {
            Ok(url) => Ok(url),
            Err(first_err) => match self
                .download_url_pc_with_agent(fid, QUARK_PC_USER_AGENT)
                .await
            {
                Ok(url) => Ok(url),
                Err(_) => Err(first_err),
            },
        }
    }

    async fn download_url_pc_with_agent(&self, fid: &str, user_agent: &str) -> Result<String> {
        let req = DownloadUrlsRequest {
            fids: vec![fid.to_string()],
        };
        let response = self
            .http
            .post(format!(
                "{PC_API_BASE}/1/clouddrive/file/download?pr=ucpro&fr=pc&sys=win32&ve=2.5.56&ut=&guid="
            ))
            .header("User-Agent", user_agent)
            .header(COOKIE, &self.cookie)
            .json(&req)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "pc download url request failed: {status}: {}",
                compact_body(&body)
            );
        }

        let res = response.json::<DownloadUrlsResponse>().await?;
        if res.status != 200 {
            bail!("pc download url failed: {} ({})", res.message, res.code);
        }

        res.into_map()
            .remove(fid)
            .with_context(|| format!("pc download url not returned for fid: {fid}"))
    }

    async fn download_url_from(
        &self,
        base_url: &str,
        fid: &str,
        user_agent: &str,
    ) -> Result<String> {
        let req = DownloadUrlsRequest {
            fids: vec![fid.to_string()],
        };
        let response = self
            .http
            .post(format!(
                "{base_url}/1/clouddrive/file/download?pr=ucpro&fr=pc"
            ))
            .header("User-Agent", user_agent)
            .header(COOKIE, &self.cookie)
            .json(&req)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "download url request failed: {status}: {}",
                compact_body(&body)
            );
        }

        let res = response.json::<DownloadUrlsResponse>().await?;

        if res.status != 200 {
            bail!("download url failed: {} ({})", res.message, res.code);
        }

        res.into_map()
            .remove(fid)
            .with_context(|| format!("download url not returned for fid: {fid}"))
    }

    async fn share_token(&self, pwd_id: &str, password: &str) -> Result<String> {
        let req = ShareTokenRequest {
            pwd_id: pwd_id.to_string(),
            passcode: password.to_string(),
        };
        let response = self
            .http
            .post(format!(
                "{PC_API_BASE}/1/clouddrive/share/sharepage/token?pr=ucpro&fr=pc&uc_param_str=&__dt={}&__t={}",
                pseudo_dt(),
                now_millis()
            ))
            .header(COOKIE, &self.cookie)
            .json(&req)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "share token request failed: {status}: {}",
                compact_body(&body)
            );
        }

        let res = response.json::<ShareTokenResponse>().await?;
        if res.status != 200 {
            bail!("share token failed: {} ({})", res.message, res.code);
        }
        res.data
            .and_then(|data| non_empty(data.stoken))
            .context("share token not returned; link may be invalid or password is wrong")
    }

    async fn share_detail(
        &self,
        pwd_id: &str,
        stoken: &str,
        pdir_fid: &str,
    ) -> Result<Vec<ShareFile>> {
        let mut page = 1;
        let mut files = Vec::new();

        loop {
            let url = format!(
                "{PC_API_BASE}/1/clouddrive/share/sharepage/detail?pr=ucpro&fr=pc&uc_param_str=&pwd_id={}&stoken={}&pdir_fid={}&force=0&_page={}&_size=50&_sort=file_type:asc,updated_at:desc&__dt={}&__t={}",
                url_encode(pwd_id),
                url_encode(stoken),
                url_encode(pdir_fid),
                page,
                pseudo_dt(),
                now_millis()
            );
            let response = self
                .http
                .get(url)
                .header(COOKIE, &self.cookie)
                .send()
                .await?;
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                bail!(
                    "share detail request failed: {status}: {}",
                    compact_body(&body)
                );
            }

            let res = response.json::<ShareDetailResponse>().await?;
            if res.status != 200 {
                bail!("share detail failed: {} ({})", res.message, res.code);
            }

            let total = res.metadata.total as usize;
            let count = res.metadata.count as usize;
            let size = res.metadata.size as usize;
            files.extend(res.data.list);
            if total == 0 || count < size || files.len() >= total {
                break;
            }
            page += 1;
        }

        Ok(files)
    }

    async fn resolve_share_selection(
        &self,
        share_url: &str,
        explicit_password: Option<&str>,
        wanted: Option<&str>,
    ) -> Result<ShareSelection> {
        let parsed = parse_share_url(share_url)?;
        let password = explicit_password
            .map(ToOwned::to_owned)
            .or(parsed.password)
            .unwrap_or_default();
        let stoken = self.share_token(&parsed.pwd_id, &password).await?;
        if let Some(wanted) = wanted {
            let files = self.share_files_recursive(&parsed.pwd_id, &stoken).await?;
            let file = select_share_file(files, wanted)?;
            return Ok(ShareSelection {
                pwd_id: parsed.pwd_id,
                stoken,
                roots: vec![file],
                label: wanted.to_string(),
            });
        }

        let files = self.share_detail(&parsed.pwd_id, &stoken, "0").await?;
        if files.is_empty() {
            bail!("share link contains no files");
        }

        let label = if files.len() == 1 {
            files
                .first()
                .map(|file| file.file_name.clone())
                .unwrap_or_else(|| parsed.pwd_id.clone())
        } else {
            parsed.pwd_id.clone()
        };

        Ok(ShareSelection {
            pwd_id: parsed.pwd_id,
            stoken,
            roots: files,
            label,
        })
    }

    async fn share_files_recursive(&self, pwd_id: &str, stoken: &str) -> Result<Vec<ShareFile>> {
        let mut out = Vec::new();
        let mut queue = vec![("0".to_string(), String::new())];

        while let Some((pdir_fid, base_path)) = queue.pop() {
            let files = self.share_detail(pwd_id, stoken, &pdir_fid).await?;
            for mut file in files {
                let relative_path = if base_path.is_empty() {
                    format!("/{}", file.file_name)
                } else {
                    format!("{}/{}", base_path, file.file_name)
                };
                if file.dir {
                    queue.push((file.fid.clone(), relative_path.clone()));
                }
                file.relative_path = Some(relative_path);
                out.push(file);
            }
        }

        Ok(out)
    }

    async fn create_remote_folder(&self, parent_fid: &str, name: &str) -> Result<String> {
        let req = CreateFolderRequest {
            pdir_fid: parent_fid.to_string(),
            file_name: name.to_string(),
            dir_path: String::new(),
            dir_init_lock: false,
        };
        let response = self
            .http
            .post(format!(
                "{PC_API_BASE}/1/clouddrive/file?pr=ucpro&fr=pc&uc_param_str=&__dt={}&__t={}",
                pseudo_dt(),
                now_millis()
            ))
            .header(COOKIE, &self.cookie)
            .json(&req)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "create remote folder failed: {status}: {}",
                compact_body(&body)
            );
        }

        let res = response.json::<CreateFolderResponse>().await?;
        if res.code != 0 && res.status != 200 {
            bail!(
                "create remote folder failed: {} ({})",
                res.message,
                res.code
            );
        }
        Ok(res.data.fid)
    }

    async fn save_share_items(
        &self,
        pwd_id: &str,
        stoken: &str,
        files: &[ShareFile],
        to_pdir_fid: &str,
    ) -> Result<String> {
        let fid_list = files
            .iter()
            .map(|file| file.fid.clone())
            .collect::<Vec<_>>();
        let fid_token_list = files
            .iter()
            .map(|file| {
                file.share_fid_token
                    .clone()
                    .with_context(|| format!("missing share_fid_token for {}", file.file_name))
            })
            .collect::<Result<Vec<_>>>()?;
        let source_pdir_fid = files
            .first()
            .and_then(|file| file.pdir_fid.clone())
            .unwrap_or_else(|| "0".to_string());
        let req = SaveShareRequest {
            fid_list,
            fid_token_list,
            to_pdir_fid: to_pdir_fid.to_string(),
            pwd_id: pwd_id.to_string(),
            stoken: stoken.to_string(),
            pdir_fid: source_pdir_fid,
            scene: "link".to_string(),
        };

        let response = self
            .http
            .post(format!(
                "{API_BASE}/1/clouddrive/share/sharepage/save?pr=ucpro&fr=pc&uc_param_str=&__dt={}&__t={}",
                pseudo_dt(),
                now_millis()
            ))
            .header(COOKIE, &self.cookie)
            .json(&req)
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("save share failed: {status}: {}", compact_body(&body));
        }

        let res = response.json::<SaveShareResponse>().await?;
        if res.status != 200 && res.code != 0 {
            bail!("save share failed: {} ({})", res.message, res.code);
        }
        Ok(res.data.task_id)
    }

    async fn wait_task(&self, task_id: &str) -> Result<()> {
        for retry_index in 0..80 {
            tokio::time::sleep(Duration::from_millis(800)).await;
            let url = format!(
                "{PC_API_BASE}/1/clouddrive/task?pr=ucpro&fr=pc&uc_param_str=&task_id={}&retry_index={}&__dt={}&__t={}",
                url_encode(task_id),
                retry_index,
                pseudo_dt(),
                now_millis()
            );
            let response = self
                .http
                .get(url)
                .header(COOKIE, &self.cookie)
                .send()
                .await?;
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                bail!("task query failed: {status}: {}", compact_body(&body));
            }

            let res = response.json::<TaskResponse>().await?;
            if res.status != 200 && res.code != 0 {
                bail!("task failed: {} ({})", res.message, res.code);
            }
            if res.data.status == 2 {
                return Ok(());
            }
            if res.data.status >= 3 {
                bail!(
                    "task did not finish successfully: status={}",
                    res.data.status
                );
            }
        }

        bail!("task timed out: {task_id}")
    }

    async fn download_share_selection(
        &self,
        selection: ShareSelection,
        output: Option<PathBuf>,
        chunk_size: u64,
        save_dir_fid: &str,
    ) -> Result<()> {
        let remote_tmp_name = format!("quack-download-{}-{}", selection.pwd_id, now_millis());
        eprintln!("creating remote staging folder: {remote_tmp_name}");
        let staging_fid = self
            .create_remote_folder(save_dir_fid, &remote_tmp_name)
            .await?;

        eprintln!("saving share items to remote staging folder");
        let task_id = self
            .save_share_items(
                &selection.pwd_id,
                &selection.stoken,
                &selection.roots,
                &staging_fid,
            )
            .await?;
        self.wait_task(&task_id).await?;

        eprintln!("listing saved files");
        let saved_files = self.owned_files_recursive(&staging_fid, "").await?;
        if saved_files.is_empty() {
            bail!("no files found after saving share");
        }

        let output_root = if saved_files.len() == 1 && !selection.roots.iter().any(|file| file.dir)
        {
            output.unwrap_or_else(|| PathBuf::from(&saved_files[0].file_name))
        } else {
            let root = output
                .unwrap_or_else(|| PathBuf::from("downloads"))
                .join(safe_path_component(&selection.label));
            create_dir_all(&root).await?;
            root
        };

        for file in saved_files.iter().filter(|file| !file.dir) {
            let relative = file
                .relative_path
                .as_deref()
                .unwrap_or(&file.file_name)
                .trim_start_matches('/');
            let destination =
                if saved_files.len() == 1 && !selection.roots.iter().any(|root| root.dir) {
                    output_root.clone()
                } else {
                    output_root.join(sanitize_relative_path(relative))
                };
            if let Some(parent) = destination.parent() {
                create_dir_all(parent).await?;
            }
            eprintln!("downloading {}", destination.display());
            self.download_file(file, destination, chunk_size).await?;
        }

        Ok(())
    }

    async fn owned_files_recursive(
        &self,
        root_fid: &str,
        base_path: &str,
    ) -> Result<Vec<QuarkFile>> {
        let mut out = Vec::new();
        let mut queue = vec![(root_fid.to_string(), base_path.to_string())];

        while let Some((pdir_fid, base)) = queue.pop() {
            let files = self.list_all(&pdir_fid).await?;
            for mut file in files {
                let relative_path = if base.is_empty() {
                    format!("/{}", file.file_name)
                } else {
                    format!("{}/{}", base, file.file_name)
                };
                if file.dir {
                    queue.push((file.fid.clone(), relative_path.clone()));
                }
                file.relative_path = Some(relative_path);
                out.push(file);
            }
        }

        Ok(out)
    }

    async fn download_directory(
        &self,
        dir: &QuarkFile,
        output: PathBuf,
        chunk_size: u64,
    ) -> Result<()> {
        if !dir.dir {
            bail!("target is not a directory: {}", dir.file_name);
        }
        if chunk_size == 0 {
            bail!("chunk size must be greater than zero");
        }

        let entries = self.owned_files_recursive(&dir.fid, "").await?;
        create_dir_all(&output).await?;
        let mut file_count = 0usize;

        for entry in &entries {
            let relative = entry
                .relative_path
                .as_deref()
                .unwrap_or(&entry.file_name)
                .trim_start_matches('/');
            let destination = output.join(sanitize_relative_path(relative));
            if entry.dir {
                create_dir_all(&destination).await?;
                continue;
            }
            if !entry.file {
                bail!("target is not a file: {}", entry.file_name);
            }
            if let Some(parent) = destination.parent() {
                create_dir_all(parent).await?;
            }

            file_count += 1;
            eprintln!("downloading {}", destination.display());
            self.download_file(entry, destination, chunk_size).await?;
        }

        eprintln!(
            "directory {} done: {file_count} file(s) downloaded",
            dir.file_name
        );
        Ok(())
    }

    async fn download_range(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        let mut last_err = None;
        for _ in 0..3 {
            let result = self
                .http
                .get(url)
                .header(COOKIE, &self.cookie)
                .header(RANGE, format!("bytes={start}-{end}"))
                .send()
                .await;

            match result {
                Ok(res) => {
                    let res = res.error_for_status()?;
                    let mut stream = res.bytes_stream();
                    let mut bytes = Vec::with_capacity((end - start + 1) as usize);
                    while let Some(chunk) = stream.next().await {
                        bytes.extend_from_slice(&chunk?);
                    }
                    return Ok(bytes);
                }
                Err(err) => {
                    last_err = Some(err);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }

        Err(last_err.expect("retry loop must set an error").into())
    }

    async fn content_length(&self, url: &str) -> Result<u64> {
        let res = self
            .http
            .head(url)
            .header(COOKIE, &self.cookie)
            .send()
            .await?
            .error_for_status()?;

        res.content_length()
            .context("server did not return Content-Length")
    }

    async fn download_file(
        &self,
        file: &QuarkFile,
        output: PathBuf,
        chunk_size: u64,
    ) -> Result<()> {
        if file.dir {
            bail!("target is a directory: {}", file.file_name);
        }
        if !file.file {
            bail!("target is not a file: {}", file.file_name);
        }
        if chunk_size == 0 {
            bail!("chunk size must be greater than zero");
        }

        let mut url = self.download_url(&file.fid).await?;
        let file_size = if file.size == 0 {
            self.content_length(&url).await?
        } else {
            file.size
        };
        let mut out = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&output)
            .await
            .with_context(|| format!("open output file: {}", output.display()))?;

        let mut offset = out.metadata().await?.len().min(file_size);
        if offset > 0 {
            eprintln!("resuming from {offset} bytes");
        }

        while offset < file_size {
            if is_url_expired(&url) {
                url = self.download_url(&file.fid).await?;
            }

            let end = (offset + chunk_size - 1).min(file_size - 1);
            let bytes = self.download_range(&url, offset, end).await?;
            if bytes.is_empty() {
                bail!("server returned empty range at offset {offset}");
            }

            out.seek(SeekFrom::Start(offset)).await?;
            out.write_all(&bytes).await?;
            offset += bytes.len() as u64;

            eprintln!("downloaded {}/{} bytes", offset, file_size);
        }

        out.flush().await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
struct QuarkFile {
    fid: String,
    file_name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    dir: bool,
    #[serde(default)]
    file: bool,
    #[serde(skip)]
    relative_path: Option<String>,
}

impl QuarkFile {
    fn root() -> Self {
        Self {
            fid: "0".to_string(),
            file_name: "/".to_string(),
            size: 0,
            dir: true,
            file: false,
            relative_path: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct FilesResponse {
    status: u16,
    code: u32,
    message: String,
    data: FilesData,
    metadata: FilesMetadata,
}

#[derive(Debug, Deserialize)]
struct FilesData {
    list: Vec<QuarkFile>,
}

#[derive(Debug, Deserialize)]
struct FilesMetadata {
    #[serde(rename = "_total")]
    total: u32,
}

#[derive(Debug, Serialize)]
struct DownloadUrlsRequest {
    fids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DownloadUrlsResponse {
    status: u16,
    code: u32,
    message: String,
    data: Vec<DownloadUrlItem>,
}

impl DownloadUrlsResponse {
    fn into_map(self) -> HashMap<String, String> {
        self.data
            .into_iter()
            .map(|item| (item.fid, item.download_url))
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct DownloadUrlItem {
    fid: String,
    download_url: String,
}

#[derive(Debug, Deserialize)]
struct AccountInfoResponse {
    data: Option<AccountInfo>,
}

#[derive(Debug, Deserialize)]
struct AccountInfo {
    nickname: Option<String>,
}

#[derive(Debug, Serialize)]
struct ShareTokenRequest {
    pwd_id: String,
    passcode: String,
}

#[derive(Debug, Deserialize)]
struct ShareTokenResponse {
    status: u16,
    code: u32,
    message: String,
    data: Option<ShareTokenData>,
}

#[derive(Debug, Deserialize)]
struct ShareTokenData {
    stoken: String,
}

#[derive(Debug, Deserialize)]
struct ShareDetailResponse {
    status: u16,
    code: u32,
    message: String,
    data: ShareDetailData,
    metadata: ShareDetailMetadata,
}

#[derive(Debug, Deserialize)]
struct ShareDetailData {
    list: Vec<ShareFile>,
}

#[derive(Debug, Deserialize)]
struct ShareDetailMetadata {
    #[serde(rename = "_total")]
    total: u32,
    #[serde(rename = "_count")]
    count: u32,
    #[serde(rename = "_size")]
    size: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct ShareFile {
    fid: String,
    file_name: String,
    pdir_fid: Option<String>,
    #[serde(default)]
    dir: bool,
    share_fid_token: Option<String>,
    #[serde(skip)]
    relative_path: Option<String>,
}

struct ParsedShareUrl {
    pwd_id: String,
    password: Option<String>,
}

struct ShareSelection {
    pwd_id: String,
    stoken: String,
    roots: Vec<ShareFile>,
    label: String,
}

#[derive(Debug, Serialize)]
struct CreateFolderRequest {
    pdir_fid: String,
    file_name: String,
    dir_path: String,
    dir_init_lock: bool,
}

#[derive(Debug, Deserialize)]
struct CreateFolderResponse {
    status: u16,
    code: u32,
    message: String,
    data: CreateFolderData,
}

#[derive(Debug, Deserialize)]
struct CreateFolderData {
    fid: String,
}

#[derive(Debug, Serialize)]
struct SaveShareRequest {
    fid_list: Vec<String>,
    fid_token_list: Vec<String>,
    to_pdir_fid: String,
    pwd_id: String,
    stoken: String,
    pdir_fid: String,
    scene: String,
}

#[derive(Debug, Deserialize)]
struct SaveShareResponse {
    status: u16,
    code: u32,
    message: String,
    data: SaveShareData,
}

#[derive(Debug, Deserialize)]
struct SaveShareData {
    task_id: String,
}

#[derive(Debug, Deserialize)]
struct TaskResponse {
    status: u16,
    code: u32,
    message: String,
    data: TaskData,
}

#[derive(Debug, Deserialize)]
struct TaskData {
    status: u8,
}

fn is_url_expired(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    let Some(expires) = url
        .query_pairs()
        .find(|(key, _)| key == "Expires")
        .and_then(|(_, value)| value.parse::<u64>().ok())
    else {
        return false;
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    now + 60 >= expires
}

fn compact_body(body: &str) -> String {
    let compact = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() > 300 {
        format!("{}...", &compact[..300])
    } else {
        compact
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn pseudo_dt() -> u128 {
    now_millis() % 9900 + 100
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

fn url_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn parse_share_url(raw: &str) -> Result<ParsedShareUrl> {
    let url = url::Url::parse(raw).context("share url must be a valid URL")?;
    let segments = url
        .path_segments()
        .context("share url has no path segments")?
        .collect::<Vec<_>>();
    let pwd_id = segments
        .windows(2)
        .find_map(|window| (window[0] == "s").then(|| window[1].to_string()))
        .filter(|value| !value.is_empty())
        .context("share url must contain /s/<id>")?;
    let password = url
        .query_pairs()
        .find_map(|(key, value)| (key == "pwd").then(|| value.into_owned()))
        .filter(|value| !value.is_empty());

    Ok(ParsedShareUrl { pwd_id, password })
}

fn print_login_guide() {
    println!(
        "获取有效 QUARK_COOKIE:\n\
         1. 用桌面浏览器登录 https://pan.quark.cn/。\n\
         2. 打开开发者工具 Network，刷新页面。\n\
         3. 点任意 pan.quark.cn 或 drive-pc.quark.cn 请求。\n\
         4. 在 Request Headers 里复制完整 Cookie 头，不要只复制某一个值。\n\
         5. 本地执行: export QUARK_COOKIE='key=value; key2=value2; ...'\n\
         6. 用 quarkpan check-login 验证。"
    );
}

fn select_share_file(files: Vec<ShareFile>, wanted: &str) -> Result<ShareFile> {
    let wanted = wanted.trim();
    let wanted_path = if wanted.starts_with('/') {
        wanted.to_string()
    } else {
        format!("/{wanted}")
    };

    let matches = files
        .into_iter()
        .filter(|file| {
            !file.dir
                && (file.file_name == wanted
                    || file.relative_path.as_deref() == Some(wanted)
                    || file.relative_path.as_deref() == Some(&wanted_path))
        })
        .collect::<Vec<_>>();

    match matches.len() {
        0 => bail!("file not found in share: {wanted}"),
        1 => Ok(matches.into_iter().next().expect("checked one match")),
        count => bail!("found {count} matching files; pass a share-relative path with --file"),
    }
}

fn safe_path_component(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => ch,
        })
        .collect::<String>();
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_relative_path(value: &str) -> PathBuf {
    let mut path = PathBuf::new();
    for component in Path::new(value).components() {
        if let std::path::Component::Normal(part) = component {
            path.push(safe_path_component(&part.to_string_lossy()));
        }
    }
    if path.as_os_str().is_empty() {
        PathBuf::from("download")
    } else {
        path
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::LoginGuide => {
            print_login_guide();
        }
        Command::CheckLogin => {
            let client = QuarkClient::new(require_cookie(cli.cookie)?)?;
            let info = client.account_info().await?;
            let nickname = info
                .data
                .and_then(|data| data.nickname)
                .unwrap_or_else(|| "<unknown>".to_string());
            println!("login ok: {nickname}");
        }
        Command::Ls { path } => {
            let client = QuarkClient::new(require_cookie(cli.cookie)?)?;
            let dir = client.resolve_path(&path).await?;
            if !dir.dir {
                bail!("target is not a directory: {path}");
            }
            let entries = client.list_all(&dir.fid).await?;
            for entry in entries {
                let kind = if entry.dir { "dir " } else { "file" };
                println!("{kind}\t{}\t{}\t{}", entry.size, entry.fid, entry.file_name);
            }
        }
        Command::Download {
            target,
            output,
            recursive,
            chunk_size,
        } => {
            let client = QuarkClient::new(require_cookie(cli.cookie)?)?;
            let file = if let Some(fid) = target.strip_prefix("fid:") {
                QuarkFile {
                    fid: fid.to_string(),
                    file_name: fid.to_string(),
                    size: 0,
                    dir: false,
                    file: true,
                    relative_path: None,
                }
            } else {
                client.resolve_path(&target).await?
            };

            if file.dir {
                if !recursive {
                    bail!(
                        "target is a directory: {} (use -r/--recursive to download it recursively)",
                        file.file_name
                    );
                }
                let output = output.unwrap_or_else(|| {
                    if file.file_name == "/" {
                        PathBuf::from("quark-download")
                    } else {
                        PathBuf::from(safe_path_component(&file.file_name))
                    }
                });
                client.download_directory(&file, output, chunk_size).await?;
            } else {
                let output = output.unwrap_or_else(|| PathBuf::from(&file.file_name));
                client.download_file(&file, output, chunk_size).await?;
            }
        }
        Command::ShareDownload {
            share_url,
            output,
            file,
            password,
            chunk_size,
            save_dir_fid,
        } => {
            let client = QuarkClient::new(require_cookie(cli.cookie)?)?;
            let selection = client
                .resolve_share_selection(&share_url, password.as_deref(), file.as_deref())
                .await?;
            client
                .download_share_selection(selection, output, chunk_size, &save_dir_fid)
                .await?;
        }
    }

    Ok(())
}

fn require_cookie(cookie: Option<String>) -> Result<String> {
    cookie.context("missing cookie; set QUARK_COOKIE or pass --cookie. Run `cargo run -- login-guide` for steps")
}
