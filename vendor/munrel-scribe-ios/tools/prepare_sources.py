#!/usr/bin/env python3
"""Produce namespaced sources without changing literals, comments or system headers.

The original vendor tree is hash-verified on every build. Identifier rewriting
also handles the left operand of ##, unlike a forced macro header alone.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re

PREFIX = "munrel_scribe_ios_"
FAMILIES = re.compile(r"^(?:ggml(?:_|$)|gguf(?:_|$)|llama(?:_|$)|llm_|LLM_(?:KV|TN)(?:_|$)|unicode(?:_|$)|quantize_|dequantize_|block_|iq[0-9]|kvalues_)")
# Pinned upstream's unprefixed owned class/tag/helper identifiers. System tags
# (stat, timespec, rlimit, sched_param, _Unwind_Context) are deliberately absent.
EXTRA = set("""format replace_all no_init time_meas range_nfd slot_range token_data
weight_name_comparer type_conversion_table ArrayInfo FRAGMENT_BUFFER_VARIANT_TYPE
GGUFMeta GKV GKV_Base GKV_Base_Type PackedTypes Unroll acc_C best_tokenization block
callbacks comparator cpu_feature cpuid_x86 dl_handle_deleter do_compensate do_unpack
extra_buffer_type fragment_buffer_variant free_block fs global_scope_noop_trick
hash_map hash_node impl is_type_qkk kernel_info layer_dev leaf_alloc lhs_packing_info
mmid_row_mapping naive_trie node_alloc normalization_result pair_hash probs_iterator
rhs_packing_info ring_buffer tensor_alloc tensor_traits tensor_traits_base tile_config_t
tinyBLAS tinyBLAS_PPC tinyBLAS_Q0_ARM tinyBLAS_Q0_AVX tinyBLAS_Q0_PPC tinygemm_kernel_avx
tinygemm_kernel_vnni type_to_gguf_type xcda_array_view""".split())
IDENT = re.compile(r"[A-Za-z_][A-Za-z_0-9]*")
INCLUDE = re.compile(r'[ \t]*#[ \t]*include[^\n]*(?:\n|$)')
RAW = re.compile(r'(?:u8|u|U|L)?R"([^ ()\\\t\r\n]{0,16})\(')


def owned(name):
    return bool(FAMILIES.match(name)) or name in EXTRA


def rewrite(source, names):
    # This is a compiler attribute, not the upstream global format() helper.
    source = re.sub(r'(__attribute__\s*\(\(\s*)format\b', r'\1__format__', source)
    out = []
    i = 0
    while i < len(source):
        # Include spellings name files; they are never identifiers to rename.
        if (i == 0 or source[i - 1] == '\n'):
            include = INCLUDE.match(source, i)
            if include:
                out.append(include.group()); i += len(include.group()); continue
        if source.startswith('//', i):
            end = source.find('\n', i)
            if end < 0: end = len(source)
            out.append(source[i:end]); i = end; continue
        if source.startswith('/*', i):
            end = source.find('*/', i + 2)
            if end < 0: raise ValueError('Unterminated source comment')
            end += 2; out.append(source[i:end]); i = end; continue
        raw = RAW.match(source, i)
        if raw:
            end = source.find(')' + raw.group(1) + '"', raw.end())
            if end < 0: raise ValueError('Unterminated C++ raw literal')
            end += len(raw.group(1)) + 2
            out.append(source[i:end]); i = end; continue
        if source[i] in ('"', "'"):
            quote = source[i]; end = i + 1
            while end < len(source):
                if source[end] == '\\': end += 2; continue
                if source[end] == quote: end += 1; break
                end += 1
            out.append(source[i:end]); i = end; continue
        ident = IDENT.match(source, i)
        if ident:
            name = ident.group()
            if owned(name): names.add(name); name = PREFIX + name
            out.append(name); i = ident.end(); continue
        out.append(source[i]); i += 1
    return ''.join(out)


def write_if_changed(target, data):
    # build.rs also reruns for audit-policy edits. Preserve native source
    # timestamps so that CMake can reuse the already compiled object files.
    try:
        if target.read_bytes() == data:
            return
    except FileNotFoundError:
        pass
    target.write_bytes(data)


def prepare(root, destination):
    provenance = json.loads((root / 'UPSTREAM.json').read_text())
    vendor = root / 'vendor/llama.cpp'
    actual = {str(path.relative_to(vendor)) for path in vendor.rglob('*') if path.is_file()}
    expected = set(provenance['files_sha256'])
    if actual != expected: raise ValueError('Vendor file list differs from pinned provenance')
    names = set()
    for relative, digest in provenance['files_sha256'].items():
        data = (vendor / relative).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError('Vendor source hash mismatch: ' + relative)
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        write_if_changed(target, rewrite(data.decode('utf-8'), names).encode() if target.suffix in ('.c', '.cpp', '.h', '.hpp') else data)
    header = '#pragma once\n// Generated from hash-verified pinned sources. Bridge only.\n'
    header += ''.join('#define ' + name + ' ' + PREFIX + name + '\n' for name in sorted(names))
    write_if_changed(destination / 'munrel-scribe-symbols.h', header.encode())
    write_if_changed(destination / 'symbols.json', (json.dumps(sorted(names), indent=2) + '\n').encode())
    return names


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    names = prepare(Path(__file__).resolve().parents[1], args.output)
    print('Prepared isolated pinned sources:', len(names), 'identifier mappings')
