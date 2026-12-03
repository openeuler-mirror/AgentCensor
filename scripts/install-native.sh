#!/usr/bin/env bash
# Shared deployment for source and binary installations; sourced with a staged image.
deploy() { if [[ -n $dest ]]; then "$@"; else admin "$@"; fi; }
check_commands() {
  local expected actual
  for expected in "$@"; do
    [[ -x "$dest$expected" ]] || fail "安装后缺少 $dest$expected"
    if [[ -z $dest ]]; then
      actual=$(type -P "${expected##*/}" || true)
      if [[ -z $actual || ! $actual -ef $expected ]]; then
        printf '使用 %s（当前 PATH 命中：%s）。\n' "$expected" "${actual:-未找到}" >&2
      fi
    fi
  done
}

# Install the payload, then create only those operator configs that are still missing.
configs=()
for file in "$stage"/etc/censorguard/*.yaml "$stage/usr/local/share/censorprivacy/config.yaml"; do
  if [[ -f $file ]]; then configs+=("./${file#"$stage/"}"); fi
done
deploy mkdir -p "${dest:-/}"
tar -C "$stage" --exclude='./etc/censorguard/*.yaml' --exclude='./usr/local/share/censorprivacy/config.yaml' -cf - . |
  deploy tar --no-overwrite-dir --no-same-owner -C "${dest:-/}" -xf -
if (( ${#configs[@]} )); then
  tar -C "$stage" -cf - "${configs[@]}" |
    deploy tar --skip-old-files --no-same-owner -C "${dest:-/}" -xf -
fi
if selected fs; then
  check_commands /usr/local/bin/censorfs
  [[ -x "$dest/usr/libexec/censorfs/censorfsctl" && -x "$dest/usr/libexec/censorfs/censorfsd" &&
     -x "$dest/usr/libexec/censorfs/censorfs-mounter" && -x "$dest/usr/libexec/censorfs/dsh-mounter" &&
     -f "$dest/usr/lib/systemd/system/censorfsd.service" ]] ||
    fail '安装后缺少 CensorFS 服务文件'
fi
if selected guard; then
  check_commands /usr/bin/censorguardctl
  [[ -x "$dest/usr/sbin/censorguardd" && -x "$dest/usr/bin/censorguard-grpc" &&
     -s "$dest/usr/lib/censorguard/enforce.bpf.o" && -f "$dest/usr/lib/systemd/system/censorguardd.service" ]] &&
    deploy test -f "$dest/etc/censorguard/base.yaml" || fail '安装后缺少 CensorGuard 服务文件'
fi
if selected privacy; then
  check_commands /usr/local/bin/censorprivacy
  privacy_share="$dest/usr/local/share/censorprivacy"
  model_dir="$privacy_share/models/bert4ner-base-chinese"
  ort_library="$dest/usr/local/lib/censorprivacy/libonnxruntime.so"
  for file in "$privacy_share/config.yaml" "$privacy_share/scripts/ops/entry.sh" \
    "$model_dir"/{model.onnx,tokenizer.json,config.json,manifest.json} "$ort_library"; do
    [[ -s $file ]] || fail "安装后缺少 CensorPrivacy 文件：$file"
  done
  printf 'CensorPrivacy ONNX 模型：%s\nONNX Runtime：%s\n' "$model_dir" "$ort_library"
fi
if selected scope; then check_commands /usr/local/bin/censorscoped /usr/local/bin/censorscopectl; fi
if [[ -z $dest ]]; then
  if selected guard; then
    admin systemd-sysusers /usr/lib/sysusers.d/censorguard.conf
    admin systemd-tmpfiles --create /usr/lib/tmpfiles.d/censorguard.conf
  fi
  if selected fs && ! getent group censorfs >/dev/null; then admin groupadd --system censorfs || getent group censorfs >/dev/null; fi
  if [[ -d /run/systemd/system ]] && { selected fs || selected guard; }; then admin systemctl daemon-reload; fi
fi
printf '安装完成  %s  %s\n' "${dest:-/}" "${components[*]}"
