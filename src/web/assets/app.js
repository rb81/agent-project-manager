(() => {
  'use strict';

  const state = {
    username: null,
    server: null,
    projects: [],
    tab: 'active',
    search: '',
    selectedPath: null,
    selectedTaskId: null,
    briefExpanded: false,
    activities: [],
    unreadActivity: 0,
    eventSource: null,
  };

  const $ = (id) => document.getElementById(id);

  // Theme initialization
  function initTheme() {
    const saved = localStorage.getItem('apm-theme');
    const theme = saved || (window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark');
    document.documentElement.dataset.theme = theme;
  }

  function toggleTheme() {
    const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
    document.documentElement.dataset.theme = next;
    localStorage.setItem('apm-theme', next);
  }

  // Safe HTML escaping
  function esc(str) {
    return String(str ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  // API wrapper with CSRF header
  async function api(path, options = {}) {
    const headers = Object.assign(
      { 'X-APM-Request': '1' },
      options.body ? { 'Content-Type': 'application/json' } : {},
      options.headers || {}
    );
    const res = await fetch(path, {
      method: options.method || 'GET',
      credentials: 'same-origin',
      headers,
      body: options.body ? JSON.stringify(options.body) : undefined,
    });
    if (options.raw) {
      if (!res.ok) {
        let msg = `Request failed (${res.status})`;
        try {
          const data = await res.json();
          if (data.error) msg = data.error;
        } catch (_) {}
        throw new Error(msg);
      }
      return res;
    }
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      if (res.status === 401 && path !== '/api/auth/login') {
        disconnectEvents();
        showView('login');
      }
      throw new Error(data.error || `Request failed (${res.status})`);
    }
    return data;
  }

  function showView(name) {
    for (const key of ['loading', 'setup', 'login', 'workspace']) {
      $(`view-${key}`).classList.toggle('hidden', key !== name);
    }
  }

  // Toasts
  function showToast(title, detail = '', tone = 'accent', projectPath = null) {
    const stack = $('toast-stack');
    const el = document.createElement('div');
    el.className = `toast ${tone}`;
    el.innerHTML = `
      <div>
        <div class="toast-title">${esc(title)}</div>
        ${detail ? `<div class="toast-detail">${esc(detail)}</div>` : ''}
      </div>
      <button type="button" class="toast-close" aria-label="Dismiss">&times;</button>
    `;
    const dismiss = () => el.remove();
    el.querySelector('button').addEventListener('click', (e) => {
      e.stopPropagation();
      dismiss();
    });
    if (projectPath) {
      el.style.cursor = 'pointer';
      el.addEventListener('click', () => {
        selectProjectByPath(projectPath);
        dismiss();
      });
    }
    stack.appendChild(el);
    setTimeout(dismiss, 5500);
  }

  // Modal helpers
  let activeModalCleanup = null;

  function openModal({ title, bodyHtml, footHtml, onMount }) {
    $('modal-title').textContent = title;
    $('modal-body').innerHTML = bodyHtml;
    $('modal-foot').innerHTML = footHtml || '';
    $('modal-backdrop').classList.remove('hidden');
    if (typeof onMount === 'function') {
      activeModalCleanup = onMount($('modal-body'), $('modal-foot')) || null;
    }
  }

  function closeModal() {
    $('modal-backdrop').classList.add('hidden');
    $('modal-body').innerHTML = '';
    $('modal-foot').innerHTML = '';
    if (typeof activeModalCleanup === 'function') {
      activeModalCleanup();
      activeModalCleanup = null;
    }
  }

  function confirmDialog({ title, message, confirmLabel, destructive = false, requireText = null, onConfirm }) {
    const inputHtml = requireText
      ? `<div class="field">
           <label for="confirm-match">Type <code>${esc(requireText)}</code> to confirm</label>
           <input id="confirm-match" type="text" autocomplete="off" placeholder="${esc(requireText)}">
         </div>`
      : '';
    openModal({
      title,
      bodyHtml: `<p class="muted modal-lead">${esc(message)}</p>${inputHtml}`,
      footHtml: `
        <button type="button" class="btn btn-ghost" id="confirm-cancel">Cancel</button>
        <button type="button" class="btn ${destructive ? 'btn-danger-solid' : 'btn-primary'}" id="confirm-ok" ${requireText ? 'disabled' : ''}>${esc(confirmLabel)}</button>
      `,
      onMount(body, foot) {
        const okBtn = foot.querySelector('#confirm-ok');
        foot.querySelector('#confirm-cancel').addEventListener('click', closeModal);
        if (requireText) {
          const input = body.querySelector('#confirm-match');
          input.focus();
          input.addEventListener('input', () => {
            okBtn.disabled = input.value.trim() !== requireText;
          });
        } else {
          okBtn.focus();
        }
        okBtn.addEventListener('click', async () => {
          okBtn.disabled = true;
          try {
            await onConfirm();
            closeModal();
          } catch (err) {
            showToast('Action failed', err.message, 'error');
            okBtn.disabled = false;
          }
        });
      },
    });
  }

  async function copyText(text, label = 'Copied to clipboard', showDetail = true) {
    try {
      await navigator.clipboard.writeText(text);
      showToast(label, showDetail ? (text.length > 72 ? `${text.slice(0, 72)}…` : text) : '');
    } catch (_) {
      showToast('Copy failed', 'Select and copy the text manually.', 'error');
    }
  }

  // Bootstrap auth state
  async function bootstrap() {
    initTheme();
    try {
      const status = await api('/api/auth/status');
      if (status.setup_required) {
        showView('setup');
        $('setup-username').focus();
      } else if (!status.authenticated) {
        showView('login');
        $('login-username').focus();
      } else {
        state.username = status.username;
        state.server = status.server;
        await enterWorkspace();
      }
    } catch (err) {
      showToast('Unable to reach server', err.message, 'error');
    }
  }

  async function enterWorkspace() {
    showView('workspace');
    await refreshSnapshot();
    connectEvents();
  }

  async function refreshSnapshot() {
    const data = await api('/api/snapshot');
    state.projects = data.projects || [];
    reconcileSelection();
    render();
  }

  function filteredProjects(tab = state.tab) {
    const q = state.search.trim().toLowerCase();
    return state.projects.filter((p) => {
      if (tab === 'active' && (p.archived || p.deleted)) return false;
      if (tab === 'archived' && (!p.archived || p.deleted)) return false;
      if (tab === 'trash' && !p.deleted) return false;
      if (!q) return true;
      return p.name.toLowerCase().includes(q) || p.path.toLowerCase().includes(q);
    });
  }

  function reconcileSelection() {
    const list = filteredProjects();
    if (!list.some((p) => p.path === state.selectedPath)) {
      state.selectedPath = list.length ? list[0].path : null;
      state.selectedTaskId = null;
      state.briefExpanded = false;
    }
    const project = currentProject();
    if (project && state.selectedTaskId) {
      const exists = project.milestones.some((m) => m.tasks.some((t) => t.id === state.selectedTaskId));
      if (!exists) state.selectedTaskId = null;
    }
  }

  function currentProject() {
    return state.projects.find((p) => p.path === state.selectedPath) || null;
  }

  function selectProjectByPath(path) {
    const found = state.projects.find((p) => p.path === path);
    if (!found) return;
    state.tab = found.deleted ? 'trash' : found.archived ? 'archived' : 'active';
    state.selectedPath = found.path;
    state.selectedTaskId = null;
    state.briefExpanded = false;
    render();
  }

  function taskStats(project) {
    let total = 0;
    let completed = 0;
    let inProgress = 0;
    for (const m of project.milestones) {
      for (const t of m.tasks) {
        total += 1;
        if (t.status === 'completed') completed += 1;
        else if (t.status === 'in_progress') inProgress += 1;
      }
    }
    return { total, completed, inProgress };
  }

  function stageLabel(project) {
    if (project.approved) return 'Plan approved';
    if (project.brief_approved) return 'Plan draft';
    return 'Brief draft';
  }

  function formatStatus(status) {
    if (status === 'completed') return 'Completed';
    if (status === 'in_progress') return 'In progress';
    return 'Pending';
  }

  function render() {
    // Counts
    $('count-active').textContent = state.projects.filter((p) => !p.archived && !p.deleted).length;
    $('count-archived').textContent = state.projects.filter((p) => p.archived && !p.deleted).length;
    $('count-trash').textContent = state.projects.filter((p) => p.deleted).length;

    document.querySelectorAll('.seg-btn').forEach((btn) => {
      const active = btn.dataset.tab === state.tab;
      btn.classList.toggle('active', active);
      btn.setAttribute('aria-selected', String(active));
    });

    renderProjectList();
    renderCanvas();
    renderInspector();
    renderActivity();
  }

  function renderProjectList() {
    const listEl = $('project-list');
    const items = filteredProjects();
    if (!items.length) {
      listEl.innerHTML = `<p class="muted empty-mini">${state.search ? 'No matching projects.' : `No ${state.tab} projects.`}</p>`;
      return;
    }
    listEl.innerHTML = items.map((p) => {
      const stats = taskStats(p);
      const pct = stats.total ? Math.round((stats.completed / stats.total) * 100) : 0;
      const selected = p.path === state.selectedPath;
      return `
        <button type="button" class="project-item ${selected ? 'selected' : ''}" data-path="${esc(p.path)}">
          <div class="project-item-top">
            <span class="project-item-name">${esc(p.name)}</span>
            ${stats.inProgress > 0 ? `<span class="pulse-dot" title="${stats.inProgress} task(s) in progress"></span>` : ''}
          </div>
          <div class="project-item-path" title="${esc(p.path)}">${esc(p.path)}</div>
          <div class="project-item-meta">
            <span>${esc(stageLabel(p))}</span>
            <span class="tabular">${stats.completed}/${stats.total} tasks</span>
          </div>
          <div class="mini-progress"><div class="mini-progress-fill" data-progress="${pct}"></div></div>
        </button>
      `;
    }).join('');

    listEl.querySelectorAll('.mini-progress-fill').forEach((fill) => {
      fill.style.width = `${fill.dataset.progress}%`;
    });
    listEl.querySelectorAll('.project-item').forEach((btn) => {
      btn.addEventListener('click', () => {
        state.selectedPath = btn.dataset.path;
        state.selectedTaskId = null;
        state.briefExpanded = false;
        $('sidebar').classList.remove('open');
        render();
      });
    });
  }

  function renderCanvas() {
    const project = currentProject();
    const emptyEl = $('empty-state');
    const detailEl = $('project-detail');

    if (!project) {
      emptyEl.classList.remove('hidden');
      detailEl.classList.add('hidden');
      const endpoint = `${window.location.origin}/mcp`;
      $('empty-endpoint-url').textContent = endpoint;
      $('empty-endpoint-box').classList.toggle('hidden', state.tab !== 'active');
      if (state.tab === 'active') {
        $('empty-title').textContent = state.search ? 'No matching projects' : 'No active projects yet';
        $('empty-detail').textContent = state.search
          ? 'Try clearing your search filter or switch tabs.'
          : state.server && state.server.mcp_auth_required
            ? 'Create an access token in Settings → Agent access, then ask your coding agent to plan a project for its workspace folder.'
            : 'Connect your coding agent to this MCP endpoint and ask it to plan a project for your workspace folder.';
      } else if (state.tab === 'archived') {
        $('empty-title').textContent = 'No archived projects';
        $('empty-detail').textContent = 'Archived projects are hidden from active execution and can be restored anytime.';
      } else {
        $('empty-title').textContent = 'Trash is empty';
        $('empty-detail').textContent = 'Projects soft-deleted by agents or from the UI land here until restored or permanently deleted.';
      }
      return;
    }

    emptyEl.classList.add('hidden');
    detailEl.classList.remove('hidden');

    const stats = taskStats(project);
    const canToggleCommit = !project.deleted && !project.archived && !project.approved && stats.completed === 0 && stats.inProgress === 0;
    const allTasks = project.milestones.flatMap((m) => m.tasks);
    const taskMap = new Map(allTasks.map((t) => [t.id, t]));
    const milestoneMap = new Map(project.milestones.map((m) => [m.id, m]));

    const trashBanner = project.deleted
      ? `<div class="trash-banner">
           <div>
             <strong>In Trash</strong>
             <p>Soft-deleted${project.deleted_at ? ` on ${esc(project.deleted_at)}` : ''}. Hidden from all agents until restored or permanently deleted.</p>
           </div>
           <div class="project-actions">
             <button type="button" class="btn btn-secondary btn-sm" data-action="restore">Restore</button>
             <button type="button" class="btn btn-danger-solid btn-sm" data-action="hard-delete">Delete permanently</button>
           </div>
         </div>`
      : '';

    const actionsHtml = project.deleted
      ? ''
      : `
        <button type="button" class="btn btn-secondary" data-action="export">Export JSON</button>
        <button type="button" class="btn btn-secondary" data-action="${project.archived ? 'unarchive' : 'archive'}">${project.archived ? 'Unarchive' : 'Archive'}</button>
        <button type="button" class="btn btn-danger" data-action="soft-delete">Trash</button>
      `;

    const briefNeedsClamp = project.brief.length > 360 || project.brief.split('\n').length > 6;

    const milestonesHtml = project.milestones.length
      ? project.milestones.map((m, idx) => {
          const mDone = m.tasks.filter((t) => t.status === 'completed').length;
          const mDeps = project.dependencies
            .filter((d) => d.kind === 'milestone' && d.item_id === m.id)
            .map((d) => milestoneMap.get(d.prerequisite_id))
            .filter(Boolean);

          const tasksHtml = m.tasks.length
            ? m.tasks.map((t) => {
                const tDeps = project.dependencies
                  .filter((d) => d.kind === 'task' && d.item_id === t.id)
                  .map((d) => taskMap.get(d.prerequisite_id))
                  .filter(Boolean);
                const unmetDeps = tDeps.filter((pre) => pre.status !== 'completed').length;
                const icon = t.status === 'completed' ? '✓' : t.status === 'in_progress' ? '●' : '';
                const selected = t.id === state.selectedTaskId;
                const sub = t.claimed_by
                  ? `Claimed by ${t.claimed_by}`
                  : t.status === 'completed' && t.evidence
                    ? t.evidence
                    : t.requirements;

                return `
                  <button type="button" class="task-row ${selected ? 'selected' : ''}" data-task-id="${esc(t.id)}">
                    <div class="task-row-left">
                      <span class="task-icon ${esc(t.status)}" aria-hidden="true">${icon}</span>
                      <div class="task-row-text">
                        <div class="task-row-name">${esc(t.name)}</div>
                        <div class="task-row-sub">${esc(sub)}</div>
                      </div>
                    </div>
                    <div class="task-row-right">
                      ${unmetDeps > 0 && t.status === 'pending' ? `<span class="dep-chip">Waiting on ${unmetDeps}</span>` : ''}
                      ${t.commit_hash ? `<span class="commit-chip">${esc(t.commit_hash.slice(0, 7))}</span>` : ''}
                      <span class="status-pill ${esc(t.status)}">${esc(formatStatus(t.status))}</span>
                    </div>
                  </button>
                `;
              }).join('')
            : `<p class="muted empty-mini">No tasks in this milestone yet.</p>`;

          return `
            <section class="milestone-card">
              <div class="milestone-head">
                <div class="milestone-title-row">
                  <span class="milestone-index">${idx + 1}</span>
                  <span class="milestone-name">${esc(m.name)}</span>
                </div>
                <div class="topbar-actions">
                  <span class="progress-summary">${mDone} / ${m.tasks.length} tasks</span>
                  <span class="status-pill ${esc(m.status)}">${esc(formatStatus(m.status))}</span>
                </div>
              </div>
              ${mDeps.length ? `<div class="milestone-deps"><span>Depends on:</span>${mDeps.map((d) => `<span class="dep-chip">${esc(d.name)}</span>`).join('')}</div>` : ''}
              <div class="task-list">${tasksHtml}</div>
            </section>
          `;
        }).join('')
      : `<div class="panel"><p class="muted empty-mini empty-panel">No milestones yet. Once the project brief is approved, an agent can add milestones and tasks.</p></div>`;

    detailEl.innerHTML = `
      ${trashBanner}
      <div class="project-header">
        <div class="project-title-block">
          <h1>${esc(project.name)}</h1>
          <button type="button" class="path-chip" data-action="copy-path" title="Copy project path">
            <span>${esc(project.path)}</span>
          </button>
        </div>
        <div class="project-actions">${actionsHtml}</div>
      </div>

      <div class="meta-strip">
        <div class="stage-steps">
          <span class="stage-pill ${project.brief_approved ? 'done' : 'current'}">1. Brief ${project.brief_approved ? 'approved' : 'draft'}</span>
          <span class="stage-pill ${project.approved ? 'done' : project.brief_approved ? 'current' : ''}">2. Plan ${project.approved ? 'approved' : 'draft'}</span>
          <span class="stage-pill ${stats.total > 0 && stats.completed === stats.total ? 'done' : project.approved ? 'current' : ''}">3. Execution</span>
        </div>
        <div class="meta-right">
          <span class="progress-summary">${stats.completed} / ${stats.total} tasks completed${stats.inProgress ? ` · ${stats.inProgress} active` : ''}</span>
          <button type="button" class="btn btn-secondary btn-sm" data-action="toggle-commit" ${canToggleCommit ? '' : 'disabled'} title="${canToggleCommit ? 'Toggle whether tasks require a Git commit hash' : 'Commit policy can only be changed while in draft before work begins'}">
            ${project.require_commit ? 'Commits: Required' : 'Commits: Optional'}
          </button>
        </div>
      </div>

      <section class="panel">
        <div class="panel-head">
          <h2>Project Brief</h2>
          <div class="topbar-actions">
            ${briefNeedsClamp ? `<button type="button" class="btn btn-ghost btn-sm" data-action="toggle-brief">${state.briefExpanded ? 'Collapse' : 'Expand'}</button>` : ''}
            <button type="button" class="btn btn-ghost btn-sm" data-action="copy-brief">Copy brief</button>
          </div>
        </div>
        <div class="brief-body ${briefNeedsClamp && !state.briefExpanded ? 'clamped' : ''}">${esc(project.brief)}</div>
      </section>

      <section class="milestones-section">
        <div class="section-heading">
          <h2>Milestones &amp; Tasks</h2>
          <span class="progress-summary">${project.milestones.length} milestone(s)</span>
        </div>
        ${milestonesHtml}
      </section>
    `;

    // Bind project actions
    detailEl.querySelectorAll('[data-action]').forEach((btn) => {
      btn.addEventListener('click', () => handleProjectAction(btn.dataset.action, project));
    });

    detailEl.querySelectorAll('.task-row').forEach((row) => {
      row.addEventListener('click', () => {
        state.selectedTaskId = row.dataset.taskId;
        render();
      });
    });
  }

  function renderInspector() {
    const el = $('inspector');
    const project = currentProject();
    if (!project || !state.selectedTaskId) {
      el.classList.add('hidden');
      el.innerHTML = '';
      return;
    }

    let task = null;
    let milestone = null;
    for (const m of project.milestones) {
      const found = m.tasks.find((t) => t.id === state.selectedTaskId);
      if (found) {
        task = found;
        milestone = m;
        break;
      }
    }
    if (!task) {
      el.classList.add('hidden');
      return;
    }

    const allTasks = project.milestones.flatMap((m) => m.tasks);
    const taskMap = new Map(allTasks.map((t) => [t.id, t]));
    const prereqs = project.dependencies
      .filter((d) => d.kind === 'task' && d.item_id === task.id)
      .map((d) => taskMap.get(d.prerequisite_id))
      .filter(Boolean);
    const dependents = project.dependencies
      .filter((d) => d.kind === 'task' && d.prerequisite_id === task.id)
      .map((d) => taskMap.get(d.item_id))
      .filter(Boolean);

    el.classList.remove('hidden');
    el.innerHTML = `
      <div class="inspector-head">
        <div>
          <h2>${esc(task.name)}</h2>
          <div class="inspector-tags">
            <span class="status-pill ${esc(task.status)}">${esc(formatStatus(task.status))}</span>
            <span class="muted inspector-milestone">${esc(milestone.name)}</span>
          </div>
        </div>
        <button type="button" class="icon-btn" id="btn-close-inspector" aria-label="Close inspector">&times;</button>
      </div>
      <div class="inspector-body">
        ${task.claimed_by ? `
          <div class="claim-card">
            <div>
              <div class="claim-label">Actively claimed</div>
              <div class="claim-name">${esc(task.claimed_by)}</div>
            </div>
            <button type="button" class="btn btn-danger btn-sm" id="btn-release-claim">Release</button>
          </div>
        ` : ''}

        <div class="detail-group">
          <h3>Completion requirements</h3>
          <div class="detail-box">${esc(task.requirements)}</div>
        </div>

        ${task.evidence ? `
          <div class="detail-group">
            <h3>Completion evidence</h3>
            <div class="detail-box">${esc(task.evidence)}</div>
          </div>
        ` : ''}

        ${task.commit_hash ? `
          <div class="detail-group">
            <h3>Git commit</h3>
            <div class="endpoint-box">
              <code class="commit-code">${esc(task.commit_hash)}</code>
              <button type="button" class="btn btn-secondary btn-sm" id="btn-copy-commit">Copy</button>
            </div>
          </div>
        ` : ''}

        ${prereqs.length ? `
          <div class="detail-group">
            <h3>Depends on</h3>
            <div class="stack dep-stack">
              ${prereqs.map((pre) => `
                <button type="button" class="dep-chip dep-link" data-jump-task="${esc(pre.id)}">
                  <span>${esc(pre.name)}</span>
                  <span class="status-pill ${esc(pre.status)}">${esc(formatStatus(pre.status))}</span>
                </button>
              `).join('')}
            </div>
          </div>
        ` : ''}

        ${dependents.length ? `
          <div class="detail-group">
            <h3>Blocks</h3>
            <div class="stack dep-stack">
              ${dependents.map((dep) => `
                <button type="button" class="dep-chip dep-link" data-jump-task="${esc(dep.id)}">
                  <span>${esc(dep.name)}</span>
                  <span class="status-pill ${esc(dep.status)}">${esc(formatStatus(dep.status))}</span>
                </button>
              `).join('')}
            </div>
          </div>
        ` : ''}

        <div class="detail-group">
          <h3>Task ID</h3>
          <div class="endpoint-box">
            <code class="task-id-code">${esc(task.id)}</code>
            <button type="button" class="btn btn-secondary btn-sm" id="btn-copy-task-id">Copy</button>
          </div>
        </div>
      </div>
    `;

    el.querySelector('#btn-close-inspector').addEventListener('click', () => {
      state.selectedTaskId = null;
      render();
    });
    el.querySelector('#btn-copy-task-id').addEventListener('click', () => copyText(task.id, 'Task ID copied'));
    const copyCommit = el.querySelector('#btn-copy-commit');
    if (copyCommit) copyCommit.addEventListener('click', () => copyText(task.commit_hash, 'Commit hash copied'));
    const releaseBtn = el.querySelector('#btn-release-claim');
    if (releaseBtn) {
      releaseBtn.addEventListener('click', () => {
        confirmDialog({
          title: 'Release task claim?',
          message: `Release "${task.name}" claimed by ${task.claimed_by}? Only release a claim if the agent has stopped working.`,
          confirmLabel: 'Release claim',
          destructive: true,
          async onConfirm() {
            await api('/api/tasks/release', { method: 'POST', body: { task_id: task.id } });
            await refreshSnapshot();
          },
        });
      });
    }
    el.querySelectorAll('[data-jump-task]').forEach((btn) => {
      btn.addEventListener('click', () => {
        state.selectedTaskId = btn.dataset.jumpTask;
        render();
      });
    });
  }

  async function handleProjectAction(action, project) {
    if (action === 'copy-path') return copyText(project.path, 'Project path copied');
    if (action === 'copy-brief') return copyText(project.brief, 'Brief copied');
    if (action === 'toggle-brief') {
      state.briefExpanded = !state.briefExpanded;
      renderCanvas();
      return;
    }
    if (action === 'export') {
      return downloadExport(project.path, `${slugify(project.name)}.json`);
    }
    if (action === 'toggle-commit') {
      try {
        await api('/api/projects/commit-policy', {
          method: 'POST',
          body: { path: project.path, require_commit: !project.require_commit },
        });
        await refreshSnapshot();
      } catch (err) {
        showToast('Unable to update policy', err.message, 'error');
      }
      return;
    }
    if (action === 'archive') {
      confirmDialog({
        title: 'Archive project?',
        message: `Archive "${project.name}"? Archived projects are hidden from active execution but remain exportable and reversible.`,
        confirmLabel: 'Archive',
        async onConfirm() {
          await api('/api/projects/archive', { method: 'POST', body: { path: project.path } });
          await refreshSnapshot();
        },
      });
      return;
    }
    if (action === 'unarchive') {
      try {
        await api('/api/projects/unarchive', { method: 'POST', body: { path: project.path } });
        await refreshSnapshot();
      } catch (err) {
        showToast('Unarchive failed', err.message, 'error');
      }
      return;
    }
    if (action === 'soft-delete') {
      confirmDialog({
        title: 'Move project to Trash?',
        message: `Move "${project.name}" (${project.path}) to Trash? Any active claims will be released, and agents will no longer see it. You can restore or permanently delete it from Trash.`,
        confirmLabel: 'Move to Trash',
        destructive: true,
        async onConfirm() {
          await api('/api/projects/soft-delete', { method: 'POST', body: { path: project.path } });
          await refreshSnapshot();
        },
      });
      return;
    }
    if (action === 'restore') {
      try {
        await api('/api/projects/restore', { method: 'POST', body: { path: project.path } });
        state.tab = project.archived ? 'archived' : 'active';
        await refreshSnapshot();
      } catch (err) {
        showToast('Restore failed', err.message, 'error');
      }
      return;
    }
    if (action === 'hard-delete') {
      confirmDialog({
        title: 'Permanently delete project?',
        message: `This will irreversibly delete "${project.name}" along with all milestones, tasks, dependencies, and completion evidence.`,
        confirmLabel: 'Delete permanently',
        destructive: true,
        requireText: project.name,
        async onConfirm() {
          await api('/api/projects/hard-delete', { method: 'POST', body: { path: project.path } });
          await refreshSnapshot();
        },
      });
    }
  }

  function slugify(name) {
    return (name || 'project')
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, '-')
      .replace(/^-|-$/g, '') || 'project';
  }

  async function downloadExport(path, filename) {
    try {
      const res = await api('/api/export', {
        method: 'POST',
        body: path ? { path } : {},
        raw: true,
      });
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      showToast('Export ready', filename);
    } catch (err) {
      showToast('Export failed', err.message, 'error');
    }
  }

  function openImportModal() {
    openModal({
      title: 'Import projects',
      bodyHtml: `
        <p class="muted modal-lead">Select a portable APM JSON export file or paste JSON below. Existing project paths and IDs are never overwritten.</p>
        <div class="field">
          <label for="import-file">JSON file</label>
          <input id="import-file" type="file" accept=".json,application/json">
        </div>
        <div class="field">
          <label for="import-text">Or paste JSON document</label>
          <textarea id="import-text" placeholder='{"format_version": 2, "projects": [...]}'></textarea>
        </div>
        <div id="import-error" class="inline-alert error hidden" role="alert"></div>
      `,
      footHtml: `
        <button type="button" class="btn btn-ghost" id="import-cancel">Cancel</button>
        <button type="button" class="btn btn-primary" id="import-submit">Import</button>
      `,
      onMount(body, foot) {
        const fileInput = body.querySelector('#import-file');
        const textArea = body.querySelector('#import-text');
        const errBox = body.querySelector('#import-error');
        const submitBtn = foot.querySelector('#import-submit');

        fileInput.addEventListener('change', async () => {
          const file = fileInput.files && fileInput.files[0];
          if (!file) return;
          textArea.value = await file.text();
          errBox.classList.add('hidden');
        });
        foot.querySelector('#import-cancel').addEventListener('click', closeModal);
        submitBtn.addEventListener('click', async () => {
          const documentText = textArea.value.trim();
          if (!documentText) {
            errBox.textContent = 'Select a JSON file or paste an export document.';
            errBox.classList.remove('hidden');
            return;
          }
          submitBtn.disabled = true;
          errBox.classList.add('hidden');
          try {
            const res = await api('/api/import', {
              method: 'POST',
              body: { document: documentText },
            });
            await refreshSnapshot();
            closeModal();
            showToast('Import complete', `Imported ${(res.imported || []).length} project(s).`);
          } catch (err) {
            errBox.textContent = err.message;
            errBox.classList.remove('hidden');
            submitBtn.disabled = false;
          }
        });
      },
    });
  }

  function formatDate(iso) {
    const date = new Date(iso);
    return Number.isNaN(date.getTime())
      ? iso
      : date.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
  }

  function tokenRowHtml(token) {
    const used = token.last_used_at ? `last used ${formatDate(token.last_used_at)}` : 'never used';
    return `
      <div class="token-row">
        <div class="token-row-text">
          <div class="token-row-name">${esc(token.name)}</div>
          <div class="token-row-sub"><span class="mono">${esc(token.prefix)}…</span> · created ${esc(formatDate(token.created_at))} · ${esc(used)}</div>
        </div>
        <div class="token-row-actions" data-token-id="${token.id}">
          <button type="button" class="btn btn-danger btn-sm" data-revoke>Revoke</button>
        </div>
      </div>
    `;
  }

  // Agent access: create, reveal once, list, and revoke MCP bearer tokens.
  function renderTokenManager(panel, authRequired) {
    if (!authRequired) {
      panel.innerHTML = '<div class="inline-alert warning">Token authentication is off (<code>APM_MCP_AUTH=false</code>). Anyone who can reach the MCP endpoint can read and change projects.</div>';
      return;
    }

    panel.innerHTML = `
      <p class="muted modal-lead">Each agent or machine gets its own token. Revoke one at any time to cut off that client.</p>
      <div class="field">
        <label for="token-name">New token</label>
        <form id="form-token" class="token-create" novalidate>
          <input id="token-name" type="text" maxlength="64" placeholder="e.g. Laptop, Claude Code" autocomplete="off" required>
          <button type="submit" class="btn btn-primary" id="token-submit">Create token</button>
        </form>
      </div>
      <div id="token-reveal"></div>
      <div class="field">
        <label>Active tokens</label>
        <div id="token-list" class="token-list"></div>
      </div>
    `;

    const revealEl = panel.querySelector('#token-reveal');
    const listEl = panel.querySelector('#token-list');
    let revealedSecret = null;

    const renderReveal = () => {
      revealEl.innerHTML = revealedSecret ? `
        <div class="token-reveal">
          <div>
            <strong>Copy this token now</strong>
            <p>It won't be shown again. Add it to your agent's MCP config as a bearer token.</p>
          </div>
          <div class="endpoint-box">
            <code>${esc(revealedSecret)}</code>
            <button type="button" class="btn btn-secondary btn-sm" id="copy-token">Copy</button>
          </div>
        </div>
      ` : '';
      const copyBtn = revealEl.querySelector('#copy-token');
      if (copyBtn) copyBtn.addEventListener('click', () => copyText(revealedSecret, 'Token copied', false));
    };

    const loadTokens = async () => {
      try {
        const { tokens } = await api('/api/mcp/tokens');
        listEl.innerHTML = tokens.length
          ? tokens.map(tokenRowHtml).join('')
          : '<p class="muted empty-mini">No tokens yet. Agents cannot connect until you create one.</p>';
        bindRevoke();
      } catch (err) {
        listEl.innerHTML = `<div class="inline-alert error">${esc(err.message)}</div>`;
      }
    };

    const bindRevoke = () => {
      listEl.querySelectorAll('[data-token-id]').forEach((actions) => {
        const id = Number(actions.dataset.tokenId);
        actions.querySelector('[data-revoke]').addEventListener('click', () => {
          actions.innerHTML = `
            <span class="muted token-revoke-prompt">Revoke this token?</span>
            <button type="button" class="btn btn-ghost btn-sm" data-cancel>Cancel</button>
            <button type="button" class="btn btn-danger-solid btn-sm" data-confirm>Revoke</button>
          `;
          actions.querySelector('[data-cancel]').addEventListener('click', loadTokens);
          actions.querySelector('[data-confirm]').addEventListener('click', async () => {
            try {
              await api('/api/mcp/tokens/revoke', { method: 'POST', body: { id } });
            } catch (err) {
              showToast('Revoke failed', err.message, 'error');
            }
            loadTokens();
          });
        });
      });
    };

    const form = panel.querySelector('#form-token');
    const nameInput = panel.querySelector('#token-name');
    const submitBtn = panel.querySelector('#token-submit');
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      const name = nameInput.value.trim();
      if (!name) {
        nameInput.focus();
        return;
      }
      submitBtn.disabled = true;
      try {
        const res = await api('/api/mcp/tokens', { method: 'POST', body: { name } });
        nameInput.value = '';
        revealedSecret = res.secret;
        renderReveal();
        await loadTokens();
      } catch (err) {
        showToast('Unable to create token', err.message, 'error');
      } finally {
        submitBtn.disabled = false;
      }
    });

    loadTokens();
  }

  function renderAccountPanel(panel) {
    panel.innerHTML = `
      <div class="kv-grid">
        <span class="kv-label">Signed in as</span>
        <span class="kv-val">${esc(state.username || 'admin')}</span>
      </div>
      <form id="form-password" class="stack" novalidate>
        <h3 class="settings-subhead">Change admin password</h3>
        <div class="field">
          <label for="pw-current">Current password</label>
          <input id="pw-current" type="password" autocomplete="current-password" required>
        </div>
        <div class="field">
          <label for="pw-new">New password</label>
          <input id="pw-new" type="password" autocomplete="new-password" placeholder="At least 8 characters" required minlength="8">
        </div>
        <div class="field">
          <label for="pw-confirm">Confirm new password</label>
          <input id="pw-confirm" type="password" autocomplete="new-password" required minlength="8">
        </div>
        <div id="pw-feedback" class="inline-alert hidden" role="alert"></div>
        <button type="submit" class="btn btn-primary" id="pw-submit">Update password</button>
      </form>
    `;

    const form = panel.querySelector('#form-password');
    const feedback = panel.querySelector('#pw-feedback');
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      const current_password = panel.querySelector('#pw-current').value;
      const new_password = panel.querySelector('#pw-new').value;
      const confirm = panel.querySelector('#pw-confirm').value;
      feedback.classList.add('hidden');
      if (new_password.length < 8) {
        feedback.className = 'inline-alert error';
        feedback.textContent = 'New password must be at least 8 characters.';
        return;
      }
      if (new_password !== confirm) {
        feedback.className = 'inline-alert error';
        feedback.textContent = 'New passwords do not match.';
        return;
      }
      const btn = panel.querySelector('#pw-submit');
      btn.disabled = true;
      try {
        await api('/api/auth/password', {
          method: 'POST',
          body: { current_password, new_password },
        });
        form.reset();
        feedback.className = 'inline-alert success';
        feedback.textContent = 'Password updated. Other sessions have been signed out.';
      } catch (err) {
        feedback.className = 'inline-alert error';
        feedback.textContent = err.message;
      } finally {
        btn.disabled = false;
      }
    });
  }

  function renderServerPanel(panel, srv) {
    panel.innerHTML = `
      <div class="kv-grid">
        <span class="kv-label">Agent project listing</span>
        <span class="kv-val">${srv.allow_agent_list_projects ? 'Enabled' : 'Path-only'}</span>
        <span class="kv-label">MCP token authentication</span>
        <span class="kv-val">${srv.mcp_auth_required ? 'Required' : 'Disabled'}</span>
        <span class="kv-label">TLS / HTTPS enforced</span>
        <span class="kv-val">${srv.require_tls ? 'Required' : 'Optional'}</span>
        <span class="kv-label">Reverse proxy trust</span>
        <span class="kv-val">${srv.trust_proxy ? 'Enabled' : 'Disabled'}</span>
        <span class="kv-label">IP allowlist</span>
        <span class="kv-val">${srv.ip_allowlist_enabled ? 'Active' : 'Open'}</span>
      </div>
    `;
  }

  const SETTINGS_TABS = [
    ['account', 'Account'],
    ['agent', 'Agent access'],
    ['server', 'Server'],
  ];

  function openSettingsModal(initialTab = 'account') {
    const srv = state.server || {};
    openModal({
      title: 'Settings',
      bodyHtml: `
        <div class="settings-tabs" role="tablist" aria-label="Settings sections">
          ${SETTINGS_TABS.map(([key, label]) => `
            <button type="button" role="tab" class="settings-tab" data-settings-tab="${key}" aria-selected="false">${label}</button>
          `).join('')}
        </div>
        <div id="settings-panel" class="settings-panel"></div>
      `,
      footHtml: `<button type="button" class="btn btn-secondary" id="settings-close">Close</button>`,
      onMount(body, foot) {
        foot.querySelector('#settings-close').addEventListener('click', closeModal);
        const panel = body.querySelector('#settings-panel');
        const show = (tab) => {
          body.querySelectorAll('[data-settings-tab]').forEach((btn) => {
            const active = btn.dataset.settingsTab === tab;
            btn.classList.toggle('active', active);
            btn.setAttribute('aria-selected', String(active));
          });
          if (tab === 'agent') renderTokenManager(panel, Boolean(srv.mcp_auth_required));
          else if (tab === 'server') renderServerPanel(panel, srv);
          else renderAccountPanel(panel);
        };
        body.querySelectorAll('[data-settings-tab]').forEach((btn) => {
          btn.addEventListener('click', () => show(btn.dataset.settingsTab));
        });
        show(initialTab);
      },
    });
  }

  function openConnectModal() {
    const endpoint = `${window.location.origin}/mcp`;
    const authRequired = Boolean(state.server && state.server.mcp_auth_required);

    openModal({
      title: 'MCP endpoint',
      bodyHtml: `
        ${authRequired
          ? '<p class="muted modal-lead">Point your coding agent at this endpoint. Each agent authenticates with its own bearer token.</p>'
          : '<div class="inline-alert warning">Token authentication is off (<code>APM_MCP_AUTH=false</code>). Anyone who can reach this endpoint can read and change projects.</div>'}
        <div class="field">
          <label>Endpoint</label>
          <div class="endpoint-box">
            <code>${esc(endpoint)}</code>
            <button type="button" class="btn btn-secondary btn-sm" id="copy-mcp-url">Copy URL</button>
          </div>
        </div>
        ${authRequired ? `
          <div class="connect-hint">
            <span class="muted">Tokens are created and revoked in Settings.</span>
            <button type="button" class="btn btn-secondary btn-sm" id="open-agent-access">Manage tokens</button>
          </div>
        ` : ''}
        <div class="field">
          <label>Example MCP client config</label>
          <pre id="mcp-snippet" class="code-block"></pre>
        </div>
      `,
      footHtml: `
        <button type="button" class="btn btn-secondary" id="copy-mcp-snippet">Copy JSON</button>
        <button type="button" class="btn btn-primary" id="connect-done">Done</button>
      `,
      onMount(body, foot) {
        const server = { type: 'http', url: endpoint };
        if (authRequired) {
          server.headers = { Authorization: 'Bearer <your-token>' };
        }
        const snippet = JSON.stringify({ mcpServers: { apm: server } }, null, 2);
        body.querySelector('#mcp-snippet').textContent = snippet;

        body.querySelector('#copy-mcp-url').addEventListener('click', () => copyText(endpoint, 'Endpoint copied'));
        const manage = body.querySelector('#open-agent-access');
        if (manage) {
          manage.addEventListener('click', () => {
            closeModal();
            openSettingsModal('agent');
          });
        }
        foot.querySelector('#copy-mcp-snippet').addEventListener('click', () => copyText(snippet, 'Config JSON copied', false));
        foot.querySelector('#connect-done').addEventListener('click', closeModal);
      },
    });
  }

  // Live SSE events & in-app notifications
  function setLiveStatus(status, label) {
    const pill = $('live-pill');
    pill.className = `live-pill ${status}`;
    $('live-label').textContent = label;
  }

  function connectEvents() {
    disconnectEvents();
    setLiveStatus('connecting', 'Connecting');
    const es = new EventSource('/api/events', { withCredentials: true });
    state.eventSource = es;

    es.onopen = () => setLiveStatus('live', 'Live');
    es.onerror = () => setLiveStatus('connecting', 'Reconnecting');
    es.addEventListener('update', async (ev) => {
      try {
        const payload = JSON.parse(ev.data);
        state.activities.unshift(payload);
        if (state.activities.length > 40) state.activities.pop();
        state.unreadActivity += 1;
        showToast(payload.title, payload.detail, 'accent', payload.project_path);
        await refreshSnapshot();
      } catch (_) {}
    });
  }

  function disconnectEvents() {
    if (state.eventSource) {
      state.eventSource.close();
      state.eventSource = null;
    }
  }

  function renderActivity() {
    const badge = $('activity-badge');
    badge.classList.toggle('hidden', state.unreadActivity === 0);
    const list = $('activity-list');
    if (!state.activities.length) {
      list.innerHTML = `<p class="muted empty-mini">Events appear here in real time while the UI is open.</p>`;
      return;
    }
    list.innerHTML = state.activities.map((item) => {
      const time = item.timestamp_ms ? new Date(item.timestamp_ms).toLocaleTimeString() : 'just now';
      return `
        <div class="activity-item" data-path="${esc(item.project_path || '')}">
          <div class="activity-title">${esc(item.title)}</div>
          ${item.detail ? `<div class="activity-detail">${esc(item.detail)}</div>` : ''}
          <div class="activity-time">${esc(time)}</div>
        </div>
      `;
    }).join('');
    list.querySelectorAll('.activity-item').forEach((node) => {
      node.addEventListener('click', () => {
        if (node.dataset.path) selectProjectByPath(node.dataset.path);
        $('activity-popover').classList.add('hidden');
      });
    });
  }

  // Event wiring
  $('form-setup').addEventListener('submit', async (e) => {
    e.preventDefault();
    const username = $('setup-username').value.trim();
    const password = $('setup-password').value;
    const confirm = $('setup-confirm').value;
    const errEl = $('setup-error');
    errEl.classList.add('hidden');

    if (!username) {
      errEl.textContent = 'Username is required.';
      errEl.classList.remove('hidden');
      return;
    }
    if (password.length < 8) {
      errEl.textContent = 'Password must be at least 8 characters.';
      errEl.classList.remove('hidden');
      return;
    }
    if (password !== confirm) {
      errEl.textContent = 'Passwords do not match.';
      errEl.classList.remove('hidden');
      return;
    }
    const btn = $('setup-submit');
    btn.disabled = true;
    try {
      const res = await api('/api/auth/setup', { method: 'POST', body: { username, password } });
      const status = await api('/api/auth/status');
      state.username = res.username;
      state.server = status.server;
      await enterWorkspace();
    } catch (err) {
      errEl.textContent = err.message;
      errEl.classList.remove('hidden');
    } finally {
      btn.disabled = false;
    }
  });

  $('form-login').addEventListener('submit', async (e) => {
    e.preventDefault();
    const username = $('login-username').value.trim();
    const password = $('login-password').value;
    const errEl = $('login-error');
    errEl.classList.add('hidden');
    const btn = $('login-submit');
    btn.disabled = true;
    try {
      const res = await api('/api/auth/login', { method: 'POST', body: { username, password } });
      const status = await api('/api/auth/status');
      state.username = res.username;
      state.server = status.server;
      $('login-password').value = '';
      await enterWorkspace();
    } catch (err) {
      errEl.textContent = err.message;
      errEl.classList.remove('hidden');
    } finally {
      btn.disabled = false;
    }
  });

  $('btn-logout').addEventListener('click', async () => {
    disconnectEvents();
    try {
      await api('/api/auth/logout', { method: 'POST' });
    } catch (_) {}
    state.projects = [];
    state.selectedPath = null;
    state.selectedTaskId = null;
    showView('login');
    $('login-username').focus();
  });

  document.querySelectorAll('.seg-btn').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.tab = btn.dataset.tab;
      reconcileSelection();
      render();
    });
  });

  $('project-search').addEventListener('input', (e) => {
    state.search = e.target.value;
    reconcileSelection();
    render();
  });

  $('btn-import').addEventListener('click', openImportModal);
  $('btn-export-all').addEventListener('click', () => downloadExport(null, 'apm-projects.json'));
  $('btn-connect').addEventListener('click', openConnectModal);
  $('btn-settings').addEventListener('click', () => openSettingsModal());
  $('btn-theme').addEventListener('click', toggleTheme);
  $('btn-copy-empty-endpoint').addEventListener('click', () => copyText(`${window.location.origin}/mcp`, 'Endpoint copied'));

  $('btn-sidebar-toggle').addEventListener('click', () => {
    const open = $('sidebar').classList.toggle('open');
    $('btn-sidebar-toggle').setAttribute('aria-expanded', String(open));
  });

  $('btn-activity').addEventListener('click', (e) => {
    e.stopPropagation();
    const pop = $('activity-popover');
    const opening = pop.classList.contains('hidden');
    pop.classList.toggle('hidden');
    $('btn-activity').setAttribute('aria-expanded', String(opening));
    if (opening) {
      state.unreadActivity = 0;
      renderActivity();
    }
  });

  $('btn-clear-activity').addEventListener('click', () => {
    state.activities = [];
    state.unreadActivity = 0;
    renderActivity();
  });

  document.addEventListener('click', (e) => {
    const pop = $('activity-popover');
    if (!pop.classList.contains('hidden') && !pop.contains(e.target) && e.target !== $('btn-activity')) {
      pop.classList.add('hidden');
      $('btn-activity').setAttribute('aria-expanded', 'false');
    }
  });

  $('modal-close').addEventListener('click', closeModal);
  $('modal-backdrop').addEventListener('click', (e) => {
    if (e.target === $('modal-backdrop')) closeModal();
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      if (!$('modal-backdrop').classList.contains('hidden')) {
        closeModal();
      } else if (state.selectedTaskId) {
        state.selectedTaskId = null;
        render();
      } else {
        $('activity-popover').classList.add('hidden');
      }
    } else if (e.key === '/' && document.activeElement.tagName !== 'INPUT' && document.activeElement.tagName !== 'TEXTAREA') {
      if (!$('view-workspace').classList.contains('hidden')) {
        e.preventDefault();
        $('project-search').focus();
      }
    }
  });

  bootstrap();
})();
