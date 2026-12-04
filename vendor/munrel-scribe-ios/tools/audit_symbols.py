#!/usr/bin/env python3
"""Fail closed before linking the private archive beside transcribe.cpp's ggml."""
import argparse
from pathlib import Path
import re
import subprocess
import importlib.util

_policy_spec = importlib.util.spec_from_file_location("scribe_source_policy", Path(__file__).with_name("prepare_sources.py"))
_policy = importlib.util.module_from_spec(_policy_spec)
_policy_spec.loader.exec_module(_policy)
EXTRA_OWNER = re.compile(r"\b(?:" + "|".join(re.escape(name) for name in sorted(_policy.EXTRA)) + r")\b")
# Match ownership at the beginning of the Itanium encoding. Local lambdas
# (_ZZNSt...), VTT/construction tables and adjustment thunks still belong to
# std; a user function merely taking std arguments does not.
STD_WEAK = re.compile(
    r"^(?:_ZN[KVRrO]*St|_ZZN[KVRrO]*St|_ZSt|"
    r"_ZT[ISVTC](?:N[KVRrO]*)?St|_ZGVN[KVRrO]*St|"
    r"_ZT(?:hn?\d+_|vn?\d+_n?\d+_)N[KVRrO]*St)"
)
PLACEMENT_ABI = {"_ZnwmPv", "_ZnamPv", "_ZdlPvS_", "_ZdaPvS_"}
# Exact inline wrappers verified in the Apple SDK's usr/include/_ctype.h.
# This is not a blanket exemption for arbitrary C functions or overloads.
DARWIN_CTYPE_ABI = {"_Z7isasciii", "_Z7isspacei", "_Z7toupperi", "_Z7toloweri", "_Z8__istypeim"}

PREFIX = 'munrel_scribe_ios_'
OWNER = re.compile(r'\b(?:ggml(?:_|\b)|gguf(?:_|\b)|llama(?:_|\b)|llm_|unicode(?:_|\b)|quantize_|dequantize_|block_)')
HELPER = re.compile(r'^(?:format|replace_all|no_init|time_meas|range_nfd|slot_range|token_data|weight_name_comparer|type_conversion_table)(?:\b|<)')


def standard_qualified_member(text, position):
    """Whether this identifier's qualifier starts at std::.

    Walk balanced template arguments backwards so std::Box<T>::format is
    distinguished from std::Box<project::format>. Only qualifiers are skipped;
    foreign template arguments are still checked by their own match.
    """
    if position < 2 or text[position - 2:position] != '::':
        return False
    end = position - 2
    while end:
        if text[end - 1] == '>':
            depth = 0
            while end:
                end -= 1
                if text[end] == '>':
                    depth += 1
                elif text[end] == '<':
                    depth -= 1
                    if depth == 0:
                        break
            if depth:
                return False
        name = re.search(r'[A-Za-z_]\w*$', text[:end])
        if not name:
            return False
        end = name.start()
        if end >= 2 and text[end - 2:end] == '::':
            end -= 2
        else:
            return name.group() == 'std'
    return False


def owns_unprefixed_type(demangled):
    if OWNER.search(demangled):
        return True
    # Generic helper names can also be legitimate standard members/types,
    # e.g. filesystem::path::format. Do not confuse them with project types.
    return any(not standard_qualified_member(demangled, match.start())
               for match in EXTRA_OWNER.finditer(demangled))


def violation(symbol, demangled, defined, weak):
    # Prefix appears inside C++ mangling too because owned types/namespaces
    # were renamed, not merely their extern-C entry points.
    if PREFIX in symbol:
        return None
    if defined:
        # Inspect mangled namespace ownership, not a demangled contains/std
        # heuristic: libc++ templates may print a return type before std::.
        mangled = symbol[1:] if symbol.startswith('__Z') else symbol
        foreign_type = owns_unprefixed_type(demangled)
        standard = STD_WEAK.match(mangled) or mangled in PLACEMENT_ABI or mangled in DARWIN_CTYPE_ABI
        compiler_helper = symbol.lstrip('_') == 'clang_call_terminate'
        if weak and not foreign_type and (standard or compiler_helper):
            return None
        return 'unisolated definition: ' + demangled
    if OWNER.search(demangled) or HELPER.match(demangled):
        return 'reference could bind to another ggml: ' + demangled
    return None


def missing_private_references(records):
    """Require closure across archive members before a Cargo build can succeed.

    Strength is irrelevant to ownership: either a weak or strong definition
    supplies the same symbol. System/std references are outside this check.
    """
    defined = {symbol for symbol, is_defined, _ in records if is_defined}
    referenced = {symbol for symbol, is_defined, _ in records
                  if not is_defined and PREFIX in symbol}
    return sorted(referenced - defined)


def audit(archive, nm='/usr/bin/nm', demangler='/usr/bin/c++filt'):
    result = subprocess.run([nm, '-g', '-m', str(archive)], check=True, capture_output=True, text=True)
    records = []
    for line in result.stdout.splitlines():
        if 'external' not in line: continue
        match = re.search(r'\s(_\S+)\s*$', line)
        if not match: raise ValueError('Unrecognized nm symbol record: ' + line)
        symbol = match.group(1)
        records.append((symbol, '(undefined)' not in line, bool(re.search(r'\bweak\b', line))))
    if not records or not any(defined for _, defined, _ in records):
        raise ValueError('No external definitions found; refusing an unaudited archive')
    # Darwin prepends one platform underscore to Itanium C++ mangling.
    spelling = '\n'.join(s[1:] if s.startswith('__Z') else s.lstrip('_') for s, _, _ in records) + '\n'
    names = subprocess.run([demangler], input=spelling, check=True, capture_output=True, text=True).stdout.splitlines()
    if len(names) != len(records): raise ValueError('Unexpected demangler output')
    failures = [error for (symbol, defined, weak), name in zip(records, names)
                if (error := violation(symbol, name, defined, weak))]
    failures += ['undefined private archive symbol: ' + symbol for symbol in missing_private_references(records)]
    if failures: raise ValueError('\n'.join(sorted(set(failures))))
    print('Isolated native archive audit passed:', len(records), 'external records')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('archive', type=Path)
    args = parser.parse_args()
    audit(args.archive)
