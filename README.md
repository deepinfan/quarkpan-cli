# quarkpan-cli

Quark drive CLI downloader using the same broad approach as
`chenqimiao/quarkdrive-webdav`: authenticate with your own `QUARK_COOKIE`, call
the Quark web drive APIs, fetch the file download URL, then download with HTTP
Range requests.

This project does not implement client private-protocol emulation, signature
forgery, or account restriction bypassing. It only uses the file access your
account can obtain from the service.

## Commands

```bash
export QUARK_COOKIE='your cookie'

cargo run --bin quarkpan -- check-login
cargo run --bin quarkpan -- ls /
cargo run --bin quarkpan -- download '/remote/file.zip' -o file.zip
cargo run --bin quarkpan -- share-download 'https://pan.quark.cn/s/xxxx?pwd=1234'
```

You can also download by file id from `ls` output:

```bash
cargo run --bin quarkpan -- download 'fid:xxxxxxxx' -o file.zip
```

For large files, the downloader writes by chunks and resumes from the existing
local file size:

```bash
cargo run --bin quarkpan -- download '/remote/big.iso' -o big.iso --chunk-size 16777216
```

To download a directory recursively, pass `-r` / `--recursive` with a directory
path. Without `-r`, downloading a directory is an error:

```bash
# Preserve the remote directory structure under ./folder
cargo run --bin quarkpan -- download -r '/remote/folder' -o ./folder

# Without -o, the target directory name is used
cargo run --bin quarkpan -- download -r '/remote/folder'
```

Existing files are resumed from their current local size. `-r` on a file just
downloads that file normally.

For a share link:

```bash
cargo run --bin quarkpan -- share-download 'https://pan.quark.cn/s/xxxx'
cargo run --bin quarkpan -- share-download 'https://pan.quark.cn/s/xxxx' --password 1234
cargo run --bin quarkpan -- share-download 'https://pan.quark.cn/s/xxxx' --file '/folder/file.zip'
```

If the share points to a folder, the CLI creates local folders and downloads all
files recursively. Internally it saves the share to a temporary folder in your
own Quark drive first, because Quark download URLs are only available for files
inside the logged-in account.

Build a single release executable:

```bash
cargo build --release
./target/release/quarkpan --help
```

Linux x64 release artifacts are published from GitHub tags:

```bash
curl -L -o quarkpan-linux-x86_64.tar.gz \
  https://github.com/deepinfan/quarkpan-cli/releases/latest/download/quarkpan-linux-x86_64.tar.gz
tar -xzf quarkpan-linux-x86_64.tar.gz
./quarkpan --help
```

## Login Cookie

The CLI needs the full Quark `Cookie` request header, not a single token value.

Manual browser method:

1. Log in at <https://pan.quark.cn/>.
2. Open browser developer tools and switch to the Network tab.
3. Refresh the page.
4. Select a request to `pan.quark.cn` or `drive-pc.quark.cn`.
5. Copy the complete `Cookie` request header.
6. Export it locally:

```bash
export QUARK_COOKIE='key=value; key2=value2; __puus=...'
cargo run --bin quarkpan -- check-login
```

QuarkPanTool method:

```bash
python quark.py
# choose option 6, log in through the opened browser
# copy the generated complete cookie from config/cookies.txt
```

You can print this guide from the CLI:

```bash
cargo run --bin quarkpan -- login-guide
```

## Implementation Notes

- `GET /1/clouddrive/file/sort?pr=ucpro&fr=pc` lists directories.
- `POST /1/clouddrive/file/download?pr=ucpro&fr=pc` returns a download URL.
- `POST /1/clouddrive/share/sharepage/token?pr=ucpro&fr=pc` returns `stoken`
  for a share link.
- `GET /1/clouddrive/share/sharepage/detail?pr=ucpro&fr=pc` lists share
  contents.
- The actual file transfer uses `Range: bytes=start-end`.
- Presigned download URLs are refreshed when their `Expires` query parameter is
  close to expiry.
- Folder share downloads preserve the share directory layout under the output
  directory.
