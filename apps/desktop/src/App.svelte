<script lang="ts">
  import { onMount } from 'svelte'
  import { invoke } from '@tauri-apps/api/core'
  import { listen } from '@tauri-apps/api/event'
  import affluxMark from './assets/afflux-mark.svg'

  // Mirrors afflux_ipc::IpcJobView (serde field names are snake_case).
  interface JobView {
    id: number
    state: string
    generation: number
    url: string
    total_len: number | null
    bytes_committed: number
    staging_path: string
    destination_path: string
  }

  // Mirrors the Rust EventDto emitted on the "service-event" channel.
  type ServiceEvent =
    | { type: 'job_updated'; view: JobView }
    | {
        type: 'job_progress'
        id: number
        bytes_committed: number
        total_len: number | null
      }
    | { type: 'job_removed'; id: number }
    | { type: 'resync' }

  interface ProgressSample {
    bytes: number
    at: number
  }

  let jobs = $state<JobView[]>([])
  let url = $state('')
  let name = $state('')
  let header = $state('')
  let error = $state('')
  let busy = $state(false)
  const samples = new Map<number, ProgressSample>()
  const speeds = $state(new Map<number, number>())

  function upsert(view: JobView) {
    const i = jobs.findIndex((j) => j.id === view.id)
    if (i >= 0) jobs[i] = view
    else jobs = [...jobs, view].toSorted((a, b) => a.id - b.id)
  }

  async function relist() {
    try {
      jobs = await invoke<JobView[]>('list_downloads')
      error = ''
    } catch (e) {
      error = String(e)
    }
  }

  function applyProgress(id: number, bytes: number, total: number | null) {
    const job = jobs.find((j) => j.id === id)
    if (job) {
      job.bytes_committed = bytes
      if (total !== null) job.total_len = total
    }
    const now = performance.now()
    const prev = samples.get(id)
    if (prev && now > prev.at) {
      const bps = ((bytes - prev.bytes) * 1000) / (now - prev.at)
      speeds.set(id, bps > 0 ? bps : 0)
    }
    samples.set(id, { bytes, at: now })
  }

  async function addDownload() {
    const u = url.trim()
    if (!u || busy) return
    busy = true
    try {
      // The Rust command returns once the job is queued; progress and
      // completion arrive over the service-event channel.
      const h = header.trim()
      const colon = h.indexOf(':')
      await invoke('add_download', {
        url: u,
        name: name.trim() ? name.trim() : null,
        segments: null,
        header:
          colon > 0 ? [h.slice(0, colon).trim(), h.slice(colon + 1).trim()] : null,
      })
      url = ''
      name = ''
      header = ''
      error = ''
      setTimeout(relist, 400)
    } catch (e) {
      error = String(e)
    } finally {
      busy = false
    }
  }

  async function act(command: string, id: number) {
    try {
      await invoke(command, { id })
      error = ''
      setTimeout(relist, 300)
    } catch (e) {
      error = String(e)
    }
  }

  onMount(() => {
    let unlisten: (() => void) | undefined
    let unlistenError: (() => void) | undefined
    relist()
    listen<ServiceEvent>('service-event', (event) => {
      const e = event.payload
      switch (e.type) {
        case 'job_updated':
          upsert(e.view)
          break
        case 'job_progress':
          applyProgress(e.id, e.bytes_committed, e.total_len)
          break
        case 'job_removed':
          jobs = jobs.filter((j) => j.id !== e.id)
          samples.delete(e.id)
          speeds.delete(e.id)
          break
        case 'resync':
          relist()
          break
      }
    }).then((fn) => (unlisten = fn))
    listen<{ message: string }>('service-error', (event) => {
      error = event.payload.message
    }).then((fn) => (unlistenError = fn))
    return () => {
      unlisten?.()
      unlistenError?.()
    }
  })

  function fmtBytes(n: number): string {
    if (n < 1024) return `${n} B`
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`
    if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MiB`
    return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GiB`
  }

  function fmtSpeed(bps: number | undefined): string {
    return bps === undefined ? '' : `${fmtBytes(Math.round(bps))}/s`
  }

  function pct(job: JobView): string {
    if (!job.total_len) return job.bytes_committed > 0 ? '…' : ''
    return `${((job.bytes_committed / job.total_len) * 100).toFixed(1)}%`
  }

  function isActive(state: string): boolean {
    return ['Downloading', 'Probing', 'Queued', 'RetryScheduled'].includes(state)
  }
</script>

<main>
  <header>
    <div class="brand">
      <img class="brand-mark" src={affluxMark} alt="" width="24" height="24" />
      <h1>Afflux</h1>
    </div>
    <span class="count">{jobs.length} job{jobs.length === 1 ? '' : 's'}</span>
  </header>

  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}

  <form
    onsubmit={(ev) => {
      ev.preventDefault()
      addDownload()
    }}
  >
    <input
      type="url"
      placeholder="https://example.com/file.zip"
      bind:value={url}
      required
    />
    <input type="text" placeholder="File name (optional)" bind:value={name} />
    <input
      type="text"
      placeholder="Header (optional): Authorization: Bearer …"
      bind:value={header}
    />
    <button type="submit" disabled={busy || !url.trim()}>Add</button>
  </form>

  <p class="hint">
    Closing this window hides Afflux to the tray — downloads keep running.
    Use the tray icon menu to show it again or quit.
  </p>

  {#if jobs.length === 0}
    <p class="empty">No downloads yet. Paste a URL above to get started.</p>
  {:else}
    <table>
      <thead>
        <tr>
          <th>Name</th>
          <th>State</th>
          <th>Progress</th>
          <th>Speed</th>
          <th></th>
        </tr>
      </thead>
      <tbody>
        {#each jobs as job (job.id)}
          <tr>
            <td class="name" title={job.destination_path}>
              {job.destination_path.split(/[\\/]/).pop() ?? job.destination_path}
              <span class="url" title={job.url}>{job.url}</span>
            </td>
            <td>{job.state}</td>
            <td>
              {fmtBytes(job.bytes_committed)}{#if job.total_len}
                / {fmtBytes(job.total_len)}{/if}
              <span class="pct">{pct(job)}</span>
            </td>
            <td>{fmtSpeed(speeds.get(job.id))}</td>
            <td class="actions">
              {#if isActive(job.state)}
                <button onclick={() => act('pause_download', job.id)}>Pause</button>
              {:else if job.state !== 'Complete'}
                <button onclick={() => act('resume_download', job.id)}>Resume</button>
              {/if}
              <button onclick={() => act('remove_download', job.id)}>Remove</button>
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  {/if}
</main>

<style>
  main {
    font-family: system-ui, sans-serif;
    padding: 1rem 1.25rem;
    color: #e6e6e6;
    background: #1b1e24;
    min-height: 100vh;
    box-sizing: border-box;
  }
  header {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    margin: 0.25rem 0 0.75rem;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }
  .brand-mark {
    display: block;
    flex: none;
  }
  h1 {
    font-size: 1.25rem;
    margin: 0;
  }
  .count {
    color: #9aa3b2;
    font-size: 0.85rem;
  }
  .error {
    background: #4a1f1f;
    border: 1px solid #8a3a3a;
    padding: 0.5rem 0.75rem;
    border-radius: 6px;
  }
  form {
    display: flex;
    gap: 0.5rem;
    margin-bottom: 1rem;
  }
  form input[type='url'] {
    flex: 2;
  }
  form input[type='text'] {
    flex: 1;
  }
  input {
    background: #262b33;
    border: 1px solid #3a414d;
    border-radius: 6px;
    color: #e6e6e6;
    padding: 0.45rem 0.6rem;
  }
  button {
    background: #2f6fed;
    border: 0;
    border-radius: 6px;
    color: #fff;
    padding: 0.45rem 0.8rem;
    cursor: pointer;
  }
  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .actions button {
    background: #333a45;
    margin-left: 0.35rem;
    padding: 0.3rem 0.6rem;
  }
  .empty {
    color: #9aa3b2;
  }
  .hint {
    color: #9aa3b2;
    font-size: 0.82rem;
    margin: 0 0 0.9rem;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font-size: 0.9rem;
  }
  th,
  td {
    text-align: left;
    padding: 0.45rem 0.5rem;
    border-bottom: 1px solid #2b3038;
    vertical-align: top;
  }
  .name {
    max-width: 22rem;
    overflow-wrap: anywhere;
  }
  .url {
    display: block;
    color: #9aa3b2;
    font-size: 0.78rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 22rem;
  }
  .pct {
    color: #9aa3b2;
    margin-left: 0.4rem;
  }
</style>
