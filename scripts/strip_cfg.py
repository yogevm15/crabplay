#!/usr/bin/env python3
"""Removes code gated on Cargo features that no longer exist.

Evaluates each `#[cfg(...)]` that names a removed feature with those
features false (others unknown): always false -> the item goes; always
true -> the attribute goes; otherwise the expression is simplified.
"""
import re, sys, os

REMOVED = {"cast", "player", "share", "headless", "playshare", "tunnel", "fairplay"}

def tokenize(e):
    return re.findall(r'all|any|not|feature\s*=\s*"[^"]*"|[A-Za-z_][A-Za-z0-9_]*(?:\s*=\s*"[^"]*")?|\(|\)|,', e)

def parse(toks, i=0):
    t = toks[i]
    if t in ("all", "any", "not"):
        assert toks[i+1] == "("
        i += 2; args = []
        while toks[i] != ")":
            a, i = parse(toks, i); args.append(a)
            if toks[i] == ",": i += 1
        return (t, args), i + 1
    return ("leaf", t), i + 1

def ev(n):
    """True / False / ('expr', text) for unknown."""
    k, v = n
    if k == "leaf":
        m = re.match(r'feature\s*=\s*"([^"]*)"', v)
        if m and m.group(1) in REMOVED:
            return False
        return ("expr", re.sub(r'\s*=\s*', ' = ', v))
    vals = [ev(a) for a in v]
    if k == "not":
        x = vals[0]
        return (not x) if isinstance(x, bool) else ("expr", f"not({x[1]})")
    if k == "all":
        if any(x is False for x in vals): return False
        rest = [x[1] for x in vals if not isinstance(x, bool)]
        if not rest: return True
        return ("expr", rest[0] if len(rest) == 1 else f"all({', '.join(rest)})")
    if k == "any":
        if any(x is True for x in vals): return True
        rest = [x[1] for x in vals if not isinstance(x, bool)]
        if not rest: return False
        return ("expr", rest[0] if len(rest) == 1 else f"any({', '.join(rest)})")

ITEM_KW = re.compile(r'\s*(pub(\([^)]*\))?\s+)?(unsafe\s+|async\s+|const\s+(?=fn)|extern\s+"[^"]*"\s+)*(fn|impl|struct|enum|trait|type|mod|const|static|use|union|macro_rules!)\b')

def item_end(src, i):
    """End offset of the item/statement/arm starting at i (after its attributes)."""
    is_item = bool(ITEM_KW.match(src, i))
    depth = 0; j = i; n = len(src)
    while j < n:
        c = src[j]
        if src.startswith("//", j):
            j = src.find("\n", j); j = n if j < 0 else j; continue
        if src.startswith("/*", j):
            j = src.find("*/", j) + 2; continue
        if c == '"' or (c == 'r' and re.match(r'r#*"', src[j:j+4]) and not src[j-1].isalnum()):
            if c == 'r':
                m = re.match(r'r(#*)"', src[j:]); hashes = m.group(1)
                end = src.find('"' + hashes, j + len(m.group(0))); j = end + 1 + len(hashes); continue
            j += 1
            while src[j] != '"':
                j += 2 if src[j] == '\\' else 1
            j += 1; continue
        if c == "'":
            m = re.match(r"'(\\.|[^\\'])'|'\\u\{[0-9a-fA-F]+\}'|'\\x[0-9a-fA-F]{2}'", src[j:])
            if m: j += len(m.group(0)); continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth < 0: return j  # end of enclosing block: item ended before it
            if depth == 0 and c == "}":
                k = j + 1
                # a block item ends here; an arm/field may be followed by ','
                m = re.match(r'[ \t]*[,;]', src[k:])
                if m and (not is_item or m.group(0).strip() == ";"): k += len(m.group(0))
                # `if cfg {} else {}` style statements are rare; stop here
                rest = src[k:k+20].lstrip()
                if is_item or not rest.startswith(("else", ".", "?", "=>", "|", "if ")):
                    return k
        elif depth == 0 and (c == ";" or (c == "," and not is_item)):
            return j + 1
        j += 1
    return n

ATTR = re.compile(r'#\[cfg\(')

def process(src):
    out = []; i = 0; changed = 0
    while True:
        m = ATTR.search(src, i)
        if not m:
            out.append(src[i:]); break
        # attribute text up to matching ')]'
        j = m.end(); depth = 1
        while depth:
            if src[j] == "(": depth += 1
            elif src[j] == ")": depth -= 1
            j += 1
        assert src[j] == "]", src[m.start():j+20]
        expr = src[m.end():j-1]
        attr_end = j + 1
        if not re.search(r'feature\s*=\s*"(%s)"' % "|".join(REMOVED), expr):
            out.append(src[i:attr_end]); i = attr_end; continue
        tree, _ = parse(tokenize(expr))
        r = ev(tree)
        line_start = src.rfind("\n", 0, m.start()) + 1
        indent_only = src[line_start:m.start()].strip() == ""
        if r is True:
            # drop the attribute (and its line if alone)
            k = attr_end
            if indent_only and src[k:k+1] == "\n":
                out.append(src[i:line_start]); i = k + 1
            else:
                out.append(src[i:m.start()]); i = k
            changed += 1
        elif r is False:
            # skip following attributes and doc comments, then the item
            k = attr_end
            while True:
                mm = re.match(r'\s*(#\[[^\n]*\]|///[^\n]*)', src[k:])
                if mm and not mm.group(1).startswith("#[cfg(") or (mm and mm.group(1).startswith("#[")):
                    k += len(mm.group(0))
                    if mm.group(1).startswith("#[") and not mm.group(1).endswith("]"):
                        break
                    continue
                break
            ws = re.match(r'\s*', src[k:]); k += len(ws.group(0))
            e = item_end(src, k)
            # remove trailing newline too
            if src[e:e+1] == "\n": e += 1
            start = line_start if indent_only else m.start()
            if indent_only:
                # doc comments and plain attributes directly above go too
                while True:
                    prev = src.rfind("\n", 0, max(start - 1, 0)) + 1
                    line = src[prev:start].strip()
                    if start > i and prev < start and (line.startswith("///") or (line.startswith("#[") and line.endswith("]") and not line.startswith("#[cfg("))):
                        start = prev
                    else:
                        break
            out.append(src[i:start])
            i = e; changed += 1
        else:
            out.append(src[i:m.start()] + "#[cfg(" + r[1] + ")]"); i = attr_end; changed += 1
    return "".join(out), changed

if __name__ == "__main__":
    total = 0
    for root, _, files in os.walk(sys.argv[1]):
        for f in files:
            if f.endswith(".rs"):
                p = os.path.join(root, f); s = open(p).read()
                s2, c = process(s)
                s2 = s2.replace('cfg!(feature = "fairplay")', 'false')
                s2 = re.sub(r'#\[cfg_attr\(not\(feature = "playshare"\), allow\(dead_code\)\)\]', '#[allow(dead_code)]', s2)
                if s2 != s:
                    open(p, "w").write(s2); total += c; print(p, c)
    print("changed", total)
