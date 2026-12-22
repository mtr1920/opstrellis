import { useEffect, useState } from "react";
import { api, errMsg, type Note } from "../api";
import { Icon } from "../icons";
import { Modal, Page } from "../ui";

// Kept while the page is closed, so an edit that couldn't be saved is still there and tried again.
const pending = { current: null as Note | null }; // edited but not yet saved
const edited = { current: null as Note | null };
const saving = { current: Promise.resolve(true) };
const timer = { current: undefined as number | undefined };

export default function Scratchpad() {
  const [notes, setNotes] = useState<Note[]>([]);
  const [current, setCurrent] = useState<Note | null>(null);
  const [status, setStatus] = useState("");
  const [removing, setRemoving] = useState<Note | null>(null);

  useEffect(() => {
    void flush().then(() => api.listNotes("note")).then((ns) => {
      const unsaved = pending.current;
      setNotes(unsaved ? [unsaved, ...ns.filter((n) => n.id !== unsaved.id)] : ns);
      setCurrent(unsaved ?? ns[0] ?? null);
    }, (e) => setStatus(errMsg(e)));
    return () => void flush(); // save edits when leaving the page
  }, []);

  /** Saves what is unsaved, after any save already running. False: the edit is still pending. */
  function flush() {
    clearTimeout(timer.current);
    const note = pending.current;
    pending.current = null;
    if (note) saving.current = saving.current.then(() => persist(note));
    return saving.current;
  }

  async function persist(note: Note) {
    try {
      const saved = await api.upsertNote({ id: note.id, title: note.title, body: note.body });
      setNotes((ns) => [saved, ...ns.filter((n) => n.id !== saved.id)]);
      setStatus("Saved");
      return true;
    } catch (e) {
      setStatus(errMsg(e));
      if (edited.current === note) {
        pending.current = note;
        clearTimeout(timer.current);
        timer.current = window.setTimeout(flush, 5000);
      }
      return false;
    }
  }

  function edit(patch: Partial<Note>) {
    if (!current) return;
    const next = { ...current, ...patch };
    setCurrent(next);
    setStatus("Editing…");
    pending.current = edited.current = next;
    clearTimeout(timer.current);
    timer.current = window.setTimeout(flush, 600);
  }

  async function select(note: Note) {
    // The list's copy of the open note can be older than the editor (debounced save).
    if (note.id === current?.id) return;
    if (!(await flush())) return;
    setCurrent(note);
    setStatus("");
  }

  async function create() {
    if (!(await flush())) return;
    try {
      const n = await api.upsertNote({ title: "", body: "" });
      setNotes((ns) => [n, ...ns]);
      setCurrent(n);
    } catch (e) { setStatus(errMsg(e)); }
  }

  async function remove(note: Note) {
    setRemoving(null);
    clearTimeout(timer.current);
    const unsaved = pending.current;
    pending.current = null;
    await saving.current; // a save landing after the delete would bring the note back
    try {
      await api.deleteNote(note.id);
    } catch (e) {
      pending.current ??= unsaved;
      setStatus(errMsg(e));
      return;
    }
    pending.current = null;
    saving.current = Promise.resolve(true);
    const rest = notes.filter((n) => n.id !== note.id);
    setNotes(rest);
    setCurrent(rest[0] ?? null);
  }

  return (
    <Page title="Scratchpad" className="scratchpad" actions={
      <button className="btn primary" onClick={create}><Icon name="plus" />New note</button>
    }>
      <div className="card notes">
        <div className="notes-list">
          {notes.length === 0 && <div className="list-empty">No notes yet.</div>}
          {notes.map((n) => (
            <button key={n.id} className={"note-item" + (current?.id === n.id ? " active" : "")} onClick={() => select(n)}>
              <span className="li-title ellipsis">{(current?.id === n.id ? current.title : n.title) || "Untitled"}</span>
              <span className="li-meta ellipsis">{(current?.id === n.id ? current.body : n.body).split("\n")[0] || "Empty note"}</span>
            </button>
          ))}
        </div>
        {current ? (
          <div className="note-editor">
            <div className="note-head">
              <input className="note-title" value={current.title} placeholder="Untitled" aria-label="Title" onChange={(e) => edit({ title: e.target.value })} />
              <span className="meta">{status}</span>
              <button className="icon-btn" title="Delete note" aria-label="Delete note" onClick={() => setRemoving(current)}><Icon name="trash" /></button>
            </div>
            <textarea className="note-body" value={current.body} placeholder="Click here and hold your dictation hotkey to start talking…"
              aria-label="Note" onChange={(e) => edit({ body: e.target.value })} />
          </div>
        ) : (
          <div className="note-editor note-none">
            <span>Create a note to start dictating drafts.</span>
          </div>
        )}
      </div>
      {removing && (
        <Modal title="Delete note?" onClose={() => setRemoving(null)}
          footer={<>
            <button className="btn" onClick={() => setRemoving(null)}>Cancel</button>
            <button className="btn danger solid" onClick={() => remove(removing)}>Delete</button>
          </>}>
          “{removing.title || "Untitled"}” is deleted. This can't be undone.
        </Modal>
      )}
    </Page>
  );
}
