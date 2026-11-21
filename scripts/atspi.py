#!/usr/bin/env python3
"""Drives a GNOME app over AT-SPI for tests.

  atspi.py dump APP            print the accessible tree of APP
  atspi.py click APP ROLE NAME activate the first ROLE named NAME (substring)
  atspi.py select APP ROLE NAME select/activate a list item or toggle
"""
import sys, time
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

def app(name):
    d = Atspi.get_desktop(0)
    for i in range(d.get_child_count()):
        a = d.get_child_at_index(i)
        if a and a.get_name() == name:
            return a
    return None

def walk(node, depth=0, out=None):
    out = [] if out is None else out
    try:
        out.append((depth, node))
        for i in range(node.get_child_count()):
            c = node.get_child_at_index(i)
            if c:
                walk(c, depth + 1, out)
    except Exception:
        pass
    return out

def act(node):
    ai = node.get_action_iface()
    if ai:
        for i in range(ai.get_n_actions()):
            if ai.get_action_name(i) in ("click", "press", "activate", "toggle", "select"):
                ai.do_action(i)
                return True
        if ai.get_n_actions():
            ai.do_action(0)
            return True
    sel = node.get_parent().get_selection_iface() if node.get_parent() else None
    if sel:
        sel.select_child(node.get_index_in_parent())
        return True
    return False

def main():
    cmd, name = sys.argv[1], sys.argv[2]
    for _ in range(50):
        a = app(name)
        if a:
            break
        time.sleep(0.2)
    else:
        sys.exit(f"no app {name}")
    nodes = walk(a)
    if cmd == "dump":
        for depth, n in nodes:
            print("  " * depth + f"{n.get_role_name()}: {n.get_name()!r}")
        return
    role, label = sys.argv[3], sys.argv[4]
    for _, n in nodes:
        if n.get_role_name() == role and label.lower() in (n.get_name() or "").lower():
            if act(n):
                print(f"{cmd} {role} {n.get_name()!r}")
                return
    sys.exit(f"no {role} {label!r}")

if __name__ == "__main__":
    main()
