#!/usr/bin/env bash
set -euo pipefail

# Builds signed static APT and DNF (RPM) repositories suitable for GitHub Pages
# from one or more prebuilt .deb and/or .rpm packages.
#
# Usage:
#   scripts/build-linux-repos.sh \
#     --out DIR \
#     --base-url URL \
#     --gpg-key-file FILE \
#     [--gpg-passphrase-file FILE] \
#     [--expected-fingerprint FPR] \
#     [--rpm-container IMAGE] \
#     [--deb FILE]... \
#     [--rpm FILE]...

OUT_DIR=""
BASE_URL=""
GPG_KEY_FILE=""
GPG_PASSPHRASE_FILE=""
EXPECTED_FPR=""
RPM_CONTAINER=""
DEBS=()
RPMS=()

while [ $# -gt 0 ]; do
    case "$1" in
        --out)
            OUT_DIR="$2"
            shift 2
            ;;
        --base-url)
            BASE_URL="${2%/}"
            shift 2
            ;;
        --gpg-key-file)
            GPG_KEY_FILE="$2"
            shift 2
            ;;
        --gpg-passphrase-file)
            GPG_PASSPHRASE_FILE="$2"
            shift 2
            ;;
        --expected-fingerprint)
            EXPECTED_FPR="$2"
            shift 2
            ;;
        --rpm-container)
            RPM_CONTAINER="$2"
            shift 2
            ;;
        --deb)
            DEBS+=("$2")
            shift 2
            ;;
        --rpm)
            RPMS+=("$2")
            shift 2
            ;;
        -h|--help)
            sed -n '4,16p' "$0"
            exit 0
            ;;
        *)
            echo "ERROR: unknown option: $1" >&2
            exit 1
            ;;
    esac
done

if [ -z "$OUT_DIR" ] || [ -z "$BASE_URL" ] || [ -z "$GPG_KEY_FILE" ]; then
    echo "ERROR: --out, --base-url, and --gpg-key-file are required" >&2
    exit 1
fi
if [ ! -f "$GPG_KEY_FILE" ]; then
    echo "ERROR: GPG key file not found: $GPG_KEY_FILE" >&2
    exit 1
fi
if [ "${#DEBS[@]}" -eq 0 ] && [ "${#RPMS[@]}" -eq 0 ]; then
    echo "ERROR: pass at least one --deb or --rpm file" >&2
    exit 1
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

export GNUPGHOME="$WORK_DIR/gnupg"
mkdir -p "$GNUPGHOME"
chmod 700 "$GNUPGHOME"

GPG_COMMON=(--batch --yes --pinentry-mode loopback)
if [ -n "$GPG_PASSPHRASE_FILE" ] && [ -s "$GPG_PASSPHRASE_FILE" ]; then
    PASS_COPY="$WORK_DIR/passphrase"
    cp "$GPG_PASSPHRASE_FILE" "$PASS_COPY"
    chmod 600 "$PASS_COPY"
    GPG_COMMON+=(--passphrase-file "$PASS_COPY")
fi

gpg "${GPG_COMMON[@]}" --import "$GPG_KEY_FILE"

mapfile -t SECRET_FPRS < <(
    gpg --batch --with-colons --list-secret-keys \
        | awk -F: '$1 == "sec" { want = 1; next } want && $1 == "fpr" { print $10; want = 0 }'
)

if [ "${#SECRET_FPRS[@]}" -eq 0 ]; then
    echo "ERROR: no secret GPG key found after import" >&2
    exit 1
fi

if [ -n "$EXPECTED_FPR" ]; then
    NORM_EXPECTED="$(printf '%s' "$EXPECTED_FPR" | tr -d '[:space:]' | tr '[:lower:]' '[:upper:]')"
    KEY_FPR=""
    for fpr in "${SECRET_FPRS[@]}"; do
        if [ "${fpr^^}" = "$NORM_EXPECTED" ]; then
            KEY_FPR="$fpr"
            break
        fi
    done
    if [ -z "$KEY_FPR" ]; then
        echo "ERROR: expected GPG fingerprint $NORM_EXPECTED not found (got: ${SECRET_FPRS[*]})" >&2
        exit 1
    fi
elif [ "${#SECRET_FPRS[@]}" -eq 1 ]; then
    KEY_FPR="${SECRET_FPRS[0]}"
else
    echo "ERROR: multiple secret GPG keys imported; pass --expected-fingerprint" >&2
    exit 1
fi

# Match the signature digest to the signing key's curve (RFC 6637 requires
# SHA-384+ for NIST P-384 and SHA-512 for P-521).
SIGN_CURVE="$(
    gpg --batch --with-colons --list-secret-keys "$KEY_FPR" \
        | awk -F: '
            $1 == "ssb" && $2 != "e" && $2 != "r" && $12 ~ /s/ { sub_curve = $17 }
            $1 == "sec" && $12 ~ /s/ { pri_curve = $17 }
            END { print (sub_curve != "" ? sub_curve : pri_curve) }
        '
)"
case "$SIGN_CURVE" in
    nistp384|brainpoolP384r1)
        GPG_DIGEST="SHA384"
        ;;
    nistp521|brainpoolP512r1|ed448)
        GPG_DIGEST="SHA512"
        ;;
    *)
        GPG_DIGEST="SHA256"
        ;;
esac
RPM_DIGEST="${GPG_DIGEST,,}"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"
touch "$OUT_DIR/.nojekyll"

# Export both ASCII-armored (.asc, used by DNF and manual verification) and
# binary (.gpg, used by APT Signed-By) public keys.
gpg --batch --armor --export "$KEY_FPR" > "$OUT_DIR/sweet-ime.asc"
gpg --batch --export "$KEY_FPR" > "$OUT_DIR/sweet-ime.gpg"
if [ ! -s "$OUT_DIR/sweet-ime.asc" ] || [ ! -s "$OUT_DIR/sweet-ime.gpg" ]; then
    echo "ERROR: failed to export GPG public key" >&2
    exit 1
fi

PUBLISHED_VERSION=""

validate_pkg_token() {
    local label="$1" val="$2"
    if [ -z "$val" ] || [[ ! "$val" =~ ^[A-Za-z0-9.+:~_-]+$ ]] || [[ "$val" == *..* ]]; then
        echo "ERROR: invalid ${label} metadata: '${val}'" >&2
        exit 1
    fi
}

# ---- APT repository ----
if [ "${#DEBS[@]}" -gt 0 ]; then
    APT_DIR="$OUT_DIR/apt"
    mkdir -p "$APT_DIR/pool/main/s/sweet-ime"
    declare -A APT_ARCH_SET=()

    for deb in "${DEBS[@]}"; do
        if [ ! -f "$deb" ]; then
            echo "ERROR: .deb not found: $deb" >&2
            exit 1
        fi
        pkg="$(dpkg-deb -f "$deb" Package)"
        ver="$(dpkg-deb -f "$deb" Version)"
        arch="$(dpkg-deb -f "$deb" Architecture)"
        validate_pkg_token "Package" "$pkg"
        validate_pkg_token "Version" "$ver"
        validate_pkg_token "Architecture" "$arch"
        cp -f -- "$deb" "$APT_DIR/pool/main/s/sweet-ime/${pkg}_${ver}_${arch}.deb"
        APT_ARCH_SET["$arch"]=1
        if [ -z "$PUBLISHED_VERSION" ]; then
            PUBLISHED_VERSION="$ver"
        fi
    done

    mapfile -t APT_ARCHES < <(printf '%s\n' "${!APT_ARCH_SET[@]}" | sort)
    for arch in "${APT_ARCHES[@]}"; do
        mkdir -p "$APT_DIR/dists/stable/main/binary-${arch}"
        (
            cd "$APT_DIR"
            dpkg-scanpackages --arch "$arch" pool/main > "dists/stable/main/binary-${arch}/Packages"
            gzip -9nc "dists/stable/main/binary-${arch}/Packages" > "dists/stable/main/binary-${arch}/Packages.gz"
        )
    done

    # Generate Release outside dists/stable first so apt-ftparchive does not hash Release itself.
    RELEASE_TMP="$WORK_DIR/Release"
    apt-ftparchive \
        -o APT::FTPArchive::Release::Origin="Sweet IME" \
        -o APT::FTPArchive::Release::Label="Sweet IME" \
        -o APT::FTPArchive::Release::Suite="stable" \
        -o APT::FTPArchive::Release::Codename="stable" \
        -o APT::FTPArchive::Release::Architectures="${APT_ARCHES[*]}" \
        -o APT::FTPArchive::Release::Components="main" \
        -o APT::FTPArchive::Release::Description="Sweet IME official APT repository" \
        release "$APT_DIR/dists/stable" > "$RELEASE_TMP"
    mv "$RELEASE_TMP" "$APT_DIR/dists/stable/Release"

    gpg "${GPG_COMMON[@]}" --local-user "$KEY_FPR" --digest-algo "$GPG_DIGEST" \
        --detach-sign --armor \
        --output "$APT_DIR/dists/stable/Release.gpg" \
        "$APT_DIR/dists/stable/Release"
    gpg "${GPG_COMMON[@]}" --local-user "$KEY_FPR" --digest-algo "$GPG_DIGEST" \
        --clearsign \
        --output "$APT_DIR/dists/stable/InRelease" \
        "$APT_DIR/dists/stable/Release"

    gpg --batch --verify "$APT_DIR/dists/stable/Release.gpg" "$APT_DIR/dists/stable/Release"
    gpg --batch --verify "$APT_DIR/dists/stable/InRelease"

    cat > "$APT_DIR/sweet-ime.sources" <<EOF
Types: deb
URIs: ${BASE_URL}/apt
Suites: stable
Components: main
Signed-By: /usr/share/keyrings/sweet-ime.gpg
EOF
fi

# ---- DNF / RPM repository ----
if [ "${#RPMS[@]}" -gt 0 ]; then
    RPM_DIR="$OUT_DIR/rpm"
    mkdir -p "$RPM_DIR"
    declare -A RPM_ARCH_SET=()

    for rpm_file in "${RPMS[@]}"; do
        if [ ! -f "$rpm_file" ]; then
            echo "ERROR: .rpm not found: $rpm_file" >&2
            exit 1
        fi
        read -r name ver rel arch < <(
            rpm -qp --qf '%{NAME} %{VERSION} %{RELEASE} %{ARCH}\n' "$rpm_file"
        )
        validate_pkg_token "RPM NAME" "$name"
        validate_pkg_token "RPM VERSION" "$ver"
        validate_pkg_token "RPM RELEASE" "$rel"
        validate_pkg_token "RPM ARCH" "$arch"
        arch_dir="$RPM_DIR/$arch"
        mkdir -p "$arch_dir"
        dst_rpm="$arch_dir/${name}-${ver}-${rel}.${arch}.rpm"
        cp -f -- "$rpm_file" "$dst_rpm"
        RPM_ARCH_SET["$arch"]=1
        if [ -z "$PUBLISHED_VERSION" ]; then
            PUBLISHED_VERSION="$ver"
        fi
    done

    mapfile -t RPM_ARCHES < <(printf '%s\n' "${!RPM_ARCH_SET[@]}" | sort)

    if [ -n "$RPM_CONTAINER" ]; then
        # Install signing tools into a local image in a secret-free step, then
        # run the actual GPG/RPM signing offline with --network=none so secrets
        # are never mounted while networked package scripts execute.
        SIGNER_IMAGE="sweet-ime-rpm-signer:local-$$"
        SIGNER_CTX="$WORK_DIR/rpm-signer-image"
        mkdir -p "$SIGNER_CTX"
        cat > "$SIGNER_CTX/Dockerfile" <<DOCKEREOF
FROM ${RPM_CONTAINER}
RUN dnf install -y --setopt=install_weak_deps=False rpm-sign gnupg2 createrepo_c && dnf clean all
DOCKEREOF
        docker build -q -t "$SIGNER_IMAGE" "$SIGNER_CTX" >/dev/null
        trap 'docker image rm -f "$SIGNER_IMAGE" >/dev/null 2>&1 || true; rm -rf "$WORK_DIR"' EXIT

        SIGN_INPUTS="$WORK_DIR/rpm-sign-inputs"
        mkdir -p "$SIGN_INPUTS"
        chmod 700 "$SIGN_INPUTS"
        cp -f "$GPG_KEY_FILE" "$SIGN_INPUTS/key.sec"
        chmod 600 "$SIGN_INPUTS/key.sec"
        cp -f "$OUT_DIR/sweet-ime.asc" "$SIGN_INPUTS/key.asc"
        chmod 644 "$SIGN_INPUTS/key.asc"
        HAS_PASS=0
        if [ -n "${PASS_COPY:-}" ]; then
            cp -f "$PASS_COPY" "$SIGN_INPUTS/pass"
            chmod 600 "$SIGN_INPUTS/pass"
            HAS_PASS=1
        fi
        RPM_DIR_ABS="$(cd "$RPM_DIR" && pwd)"
        docker run --rm --network=none --cap-drop=ALL \
            -v "$RPM_DIR_ABS:/rpm:rw" \
            -v "$SIGN_INPUTS:/inputs:ro" \
            -e KEY_FPR="$KEY_FPR" \
            -e RPM_DIGEST="$RPM_DIGEST" \
            -e HAS_PASS="$HAS_PASS" \
            -e HOST_UID="$(id -u)" \
            -e HOST_GID="$(id -g)" \
            "$SIGNER_IMAGE" bash -euo pipefail -c '
                work=$(mktemp -d)
                trap "rm -rf \"$work\"" EXIT
                export GNUPGHOME="$work/gnupg"
                mkdir -p "$GNUPGHOME"
                chmod 700 "$GNUPGHOME"
                gpg_opts=(--batch --yes --pinentry-mode loopback)
                rpm_gpg_cmd="/usr/bin/gpg gpg --homedir %{_gpg_path} --batch --yes --no-verbose --no-armor --pinentry-mode loopback --digest-algo ${RPM_DIGEST}"
                if [ "$HAS_PASS" = "1" ]; then
                    gpg_opts+=(--passphrase-file /inputs/pass)
                    rpm_gpg_cmd+=" --passphrase-file /inputs/pass"
                fi
                rpm_gpg_cmd+=" -u \"%{_gpg_name}\" -sbo %{__signature_filename} %{__plaintext_filename}"
                gpg "${gpg_opts[@]}" --import /inputs/key.sec
                rpmdb="$work/rpmdb"
                mkdir -p "$rpmdb"
                rpm --dbpath "$rpmdb" --import /inputs/key.asc
                shopt -s nullglob
                for arch_dir in /rpm/*/; do
                    [ -d "$arch_dir" ] || continue
                    for dst_rpm in "$arch_dir"*.rpm; do
                        rpmsign \
                            --define "_gpg_path $GNUPGHOME" \
                            --define "_gpg_name $KEY_FPR" \
                            --define "_gpg_digest_algo $RPM_DIGEST" \
                            --define "__gpg_sign_cmd $rpm_gpg_cmd" \
                            --addsign "$dst_rpm"
                        sig_out="$(rpm --dbpath "$rpmdb" --checksig "$dst_rpm")"
                        echo "$sig_out"
                        case "$sig_out" in
                            *"digests signatures OK"*) ;;
                            *)
                                echo "ERROR: RPM signature verification failed for $dst_rpm" >&2
                                exit 1
                                ;;
                        esac
                    done
                    createrepo_c "$arch_dir"
                done
                chown -R "$HOST_UID:$HOST_GID" /rpm 2>/dev/null || true
            '
    else
        # rpmsign invokes execve(argv[0], argv + 1, ...), so the binary path must be
        # followed by argv[0] ("gpg") before any gpg options.
        RPM_GPG_SIGN_CMD="/usr/bin/gpg gpg --homedir %{_gpg_path} --batch --yes --no-verbose --no-armor --pinentry-mode loopback --digest-algo ${RPM_DIGEST}"
        if [ -n "${PASS_COPY:-}" ]; then
            RPM_GPG_SIGN_CMD+=" --passphrase-file \"${PASS_COPY}\""
        fi
        RPM_GPG_SIGN_CMD+=' -u "%{_gpg_name}" -sbo %{__signature_filename} %{__plaintext_filename}'

        TMP_RPMDB="$WORK_DIR/rpmdb"
        mkdir -p "$TMP_RPMDB"
        rpm --dbpath "$TMP_RPMDB" --import "$OUT_DIR/sweet-ime.asc"

        for arch in "${RPM_ARCHES[@]}"; do
            arch_dir="$RPM_DIR/$arch"
            for dst_rpm in "$arch_dir"/*.rpm; do
                rpmsign \
                    --define "_gpg_path $GNUPGHOME" \
                    --define "_gpg_name $KEY_FPR" \
                    --define "_gpg_digest_algo $RPM_DIGEST" \
                    --define "__gpg_sign_cmd $RPM_GPG_SIGN_CMD" \
                    --addsign "$dst_rpm"

                sig_out="$(rpm --dbpath "$TMP_RPMDB" --checksig "$dst_rpm")"
                echo "$sig_out"
                case "$sig_out" in
                    *"digests signatures OK"*) ;;
                    *)
                        echo "ERROR: RPM signature verification failed for $dst_rpm" >&2
                        exit 1
                        ;;
                esac
            done
            createrepo_c "$arch_dir"
        done
    fi

    for arch in "${RPM_ARCHES[@]}"; do
        arch_dir="$RPM_DIR/$arch"
        gpg "${GPG_COMMON[@]}" --local-user "$KEY_FPR" --digest-algo "$GPG_DIGEST" \
            --detach-sign --armor \
            --output "$arch_dir/repodata/repomd.xml.asc" \
            "$arch_dir/repodata/repomd.xml"
        gpg --batch --verify "$arch_dir/repodata/repomd.xml.asc" "$arch_dir/repodata/repomd.xml"
    done

    cat > "$RPM_DIR/sweet-ime.repo" <<EOF
[sweet-ime]
name=Sweet IME
baseurl=${BASE_URL}/rpm/\$basearch
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=${BASE_URL}/sweet-ime.asc
EOF
fi

# ---- Landing page ----
cat > "$OUT_DIR/index.html" <<EOF
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Sweet IME Linux Package Repository</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; max-width: 760px; margin: 2.5rem auto; padding: 0 1.25rem; line-height: 1.6; color: #1f2328; }
    pre { background: #f6f8fa; border: 1px solid #d0d7de; border-radius: 6px; padding: 0.9rem 1rem; overflow-x: auto; }
    code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.92em; }
    h1, h2 { line-height: 1.25; }
    .meta { color: #59636e; font-size: 0.92rem; }
  </style>
</head>
<body>
  <h1>Sweet IME Linux Package Repository</h1>
  <p class="meta">Channel: <code>stable</code>${PUBLISHED_VERSION:+ &middot; Version: <code>${PUBLISHED_VERSION}</code>} &middot; GPG Fingerprint: <code>${KEY_FPR}</code></p>
  <p>Official signed APT and DNF repositories for <a href="https://github.com/frost-1256/sweet-ime">Sweet IME</a> (<code>x86_64</code> / <code>aarch64</code>).</p>

  <h2>Ubuntu 24.04+ / Debian 13+ (APT)</h2>
  <pre><code>sudo curl -fsSL ${BASE_URL}/sweet-ime.gpg -o /usr/share/keyrings/sweet-ime.gpg
sudo curl -fsSL ${BASE_URL}/apt/sweet-ime.sources -o /etc/apt/sources.list.d/sweet-ime.sources
sudo apt update
sudo apt install sweet-ime</code></pre>

  <h2>Fedora 41+ (DNF)</h2>
  <pre><code>sudo curl -fsSL ${BASE_URL}/rpm/sweet-ime.repo -o /etc/yum.repos.d/sweet-ime.repo
sudo dnf install sweet-ime</code></pre>

  <h2>Signing Keys &amp; Files</h2>
  <ul>
    <li><a href="./sweet-ime.asc">sweet-ime.asc</a> (ASCII-armored OpenPGP public key)</li>
    <li><a href="./sweet-ime.gpg">sweet-ime.gpg</a> (binary OpenPGP keyring for APT)</li>
    <li><a href="./apt/sweet-ime.sources">apt/sweet-ime.sources</a></li>
    <li><a href="./rpm/sweet-ime.repo">rpm/sweet-ime.repo</a></li>
  </ul>
</body>
</html>
EOF

echo "Built Linux package repositories in $OUT_DIR (version: ${PUBLISHED_VERSION:-unknown}, key: $KEY_FPR, curve: ${SIGN_CURVE:-default}, digest: $GPG_DIGEST)"
