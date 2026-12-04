#!/usr/bin/env bash
# Called by agentcensor install from CensorPrivate, with a private staging prefix.
set -euo pipefail
prefix=${1:?staging prefix required}
scratch=${2:?scratch directory required}
model_id=shibing624/bert4ner-base-chinese
model_name=${model_id##*/}
revision=$(jq -er .source_revision scripts/model/validated-model.json)
cache="$PWD/target/model-export/$revision"
model=${CP_DETECTOR_MODEL_DIR:-$cache/model}
ort=${CP_DETECTOR_ORT_LIBRARY:-}
venv="$cache/venv"

valid_model() (
  cd -- "$1" || exit 1
  jq -e --arg id "$model_id" '.model_id == $id and .precision == "float32"' manifest.json >/dev/null || exit 1
  local file digest
  for file in model.onnx tokenizer.json config.json; do
    digest=$(jq -er --arg name "$file" '.sha256[$name] | select(test("^[0-9a-f]{64}$"))' manifest.json) || exit 1
    printf '%s  %s\n' "$digest" "$file" | sha256sum --check --status || exit 1
  done
)
export_model=false
if ! valid_model "$model" 2>/dev/null; then
  if [[ -n ${CP_DETECTOR_MODEL_DIR:-} ]]; then
    printf '指定的 ONNX 模型缺少文件或清单校验失败：%s\n' "$model" >&2; exit 1
  fi
  export_model=true
fi
if "$export_model" || [[ -z $ort ]]; then
  mkdir -p "$cache"
  [[ -x $venv/bin/pip ]] || python3 -m venv "$venv"
fi
if "$export_model"; then
  torch_req=$(sed -n '/^torch==/p' scripts/model/requirements.txt)
  # Fetch the CPU wheel from PyTorch. Resolve its Python dependencies with the next install.
  "$venv/bin/python" -m pip install --no-deps "$torch_req" --index-url https://download.pytorch.org/whl/cpu
  "$venv/bin/python" -m pip install -r scripts/model/requirements.txt
  source_dir=${CP_SOURCE_MODEL_DIR:-$cache/source}
  if [[ -n ${CP_SOURCE_MODEL_DIR:-} ]]; then
    "$venv/bin/python" scripts/model/export.py --source "$source_dir" --check-source
  elif ! "$venv/bin/python" scripts/model/export.py --source "$source_dir" --check-source >/dev/null 2>&1; then
    if ! HF_ENDPOINT="${HF_ENDPOINT:-https://hf-mirror.com}" "$venv/bin/hf" download "$model_id" \
      config.json tokenizer_config.json special_tokens_map.json vocab.txt model.safetensors \
      --revision "$revision" --local-dir "$source_dir"; then
      printf '下载 %s 失败。请检查 hf-mirror.com、网络代理或 HF_ENDPOINT 设置。\n' "$model_id" >&2
      printf '已有原始权重时可设 CP_SOURCE_MODEL_DIR。已有 ONNX 和运行库时可设 CP_DETECTOR_MODEL_DIR 与 CP_DETECTOR_ORT_LIBRARY。\n' >&2
      exit 1
    fi
    "$venv/bin/python" scripts/model/export.py --source "$source_dir" --check-source
  fi
  HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 "$venv/bin/python" scripts/model/export.py \
    --source "$source_dir" --output "$scratch/export"
  valid_model "$scratch/export"
  mkdir -p "$model"
  cp -a "$scratch/export/." "$model/"
fi
if [[ -z $ort ]]; then
  ort_req=$(sed -n '/^onnxruntime==/p' scripts/model/requirements.txt)
  "$venv/bin/python" -m pip install "$ort_req"
  ort=$(find -H "$venv"/lib* -type f -path '*/onnxruntime/capi/libonnxruntime.so*' -print -quit)
fi
[[ -s $ort ]] || { printf '找不到 ONNX Runtime：%s\n' "$ort" >&2; exit 1; }
# Check the ELF header before putting a prebuilt runtime in the image.
case $(uname -m) in
  x86_64) machine='3e 00' ;;
  aarch64) machine='b7 00' ;;
  *) printf '不支持的 ONNX Runtime 架构：%s\n' "$(uname -m)" >&2; exit 1 ;;
esac
check_library() {
  local ident type_machine
  ident=$(od -An -tx1 -N6 -- "$1" | xargs)
  type_machine=$(od -An -tx1 -j16 -N4 -- "$1" | xargs)
  [[ $ident == '7f 45 4c 46 02 01' && $type_machine == "03 00 $machine" ]] || {
    printf '需要与 %s 匹配的 64 位 Linux 共享库：%s\n' "$(uname -m)" "$1" >&2
    return 1
  }
}
check_library "$ort"
model_dest="$prefix/share/censorprivacy/models/$model_name"
lib_dest="$prefix/lib/censorprivacy"
install -d "$model_dest" "$lib_dest"
for file in model.onnx tokenizer.json config.json manifest.json; do install -m644 "$model/$file" "$model_dest/"; done
if [[ -f $model/export-validation.json ]]; then install -m644 "$model/export-validation.json" "$model_dest/"; fi
install -m755 "$ort" "$lib_dest/libonnxruntime.so"
providers="$(dirname -- "$ort")/libonnxruntime_providers_shared.so"
if [[ -f $providers ]]; then
  check_library "$providers"
  install -m755 "$providers" "$lib_dest/"
fi
notices="$prefix/share/censorprivacy/licenses"
install -d "$notices/bert4ner-base-chinese"
install -m644 licenses/bert4ner-base-chinese/{LICENSE,NOTICE} "$notices/bert4ner-base-chinese/"
ort_root=$(dirname -- "$(dirname -- "$(realpath -- "$ort")")")
for file in LICENSE ThirdPartyNotices.txt; do
  if [[ -f $ort_root/$file ]]; then install -Dm644 "$ort_root/$file" "$notices/onnxruntime/$file"; fi
done
