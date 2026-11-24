//! Dave's per-frame UI: the scene, desktop and narrow layouts, and the
//! dispatch of the UI and keybinding actions they return.

use crate::backend::{BackendChoice, BackendType};
use crate::ui::keybindings::{ActiveOffers, KeyAction, KeyContext, NormalView};
use crate::ui_tools;
use crate::{
    check_keybindings, focus_queue, secret_key_bytes, ui, update, worktree, Dave, DaveAction,
    DaveOverlay, DaveResponse, KeyActionResult, OverlayResult, PendingWorktreeRemoval,
    RunConfigEditor, SceneViewAction, SendActionResult, SessionListAction, UiActionResult,
};
use notedeck::{ui::is_narrow, AppAction, AppContext, ToolOutcome};

impl Dave {
    pub(crate) fn ui(&mut self, app_ctx: &mut AppContext, ui: &mut egui::Ui) -> DaveResponse {
        // Check overlays first — take ownership so we can call &mut self
        // methods freely. Put the variant back if the overlay stays open.
        let overlay = std::mem::take(&mut self.active_overlay);
        match overlay {
            DaveOverlay::Settings => {
                match ui::settings_overlay_ui(
                    &mut self.settings_panel,
                    &self.settings,
                    app_ctx.i18n,
                    ui,
                ) {
                    OverlayResult::ApplySettings(new_settings) => {
                        self.apply_settings(new_settings.clone());
                        return DaveResponse::new(DaveAction::UpdateSettings(new_settings));
                    }
                    OverlayResult::Close => {}
                    _ => {
                        self.active_overlay = DaveOverlay::Settings;
                    }
                }
                return DaveResponse::default();
            }
            DaveOverlay::NewSessionKind => {
                let has_sessions = !self.session_manager.is_empty();
                match ui::session_kind_picker_overlay_ui(ui, has_sessions) {
                    OverlayResult::NewSessionChat => {
                        let cwd = std::env::current_dir().unwrap_or_default();
                        self.create_session_with_cwd(
                            cwd,
                            BackendChoice::plain(self.model_config.backend),
                        );
                        self.active_overlay = DaveOverlay::None;
                    }
                    OverlayResult::NewSessionAgentic => {
                        self.active_overlay = DaveOverlay::HostPicker;
                    }
                    OverlayResult::Close => {}
                    _ => {
                        self.active_overlay = DaveOverlay::NewSessionKind;
                    }
                }
                return DaveResponse::default();
            }
            DaveOverlay::HostPicker => {
                let has_sessions = !self.session_manager.is_empty();
                let known_hosts = self.known_remote_hosts();
                match ui::host_picker_overlay_ui(&self.hostname, &known_hosts, has_sessions, ui) {
                    OverlayResult::HostSelected(host) => {
                        self.directory_picker.target_host = host;
                        self.active_overlay = DaveOverlay::DirectoryPicker;
                    }
                    OverlayResult::Close => {}
                    _ => {
                        self.active_overlay = DaveOverlay::HostPicker;
                    }
                }
                return DaveResponse::default();
            }
            DaveOverlay::DirectoryPicker => {
                let has_sessions = !self.session_manager.is_empty();
                match ui::directory_picker_overlay_ui(&mut self.directory_picker, has_sessions, ui)
                {
                    OverlayResult::DirectorySelected(path) => {
                        if let Some(target_host) = self.directory_picker.target_host.take() {
                            tracing::info!(
                                "remote directory selected: {:?} on {}",
                                path,
                                target_host
                            );
                            self.queue_spawn_command(
                                &target_host,
                                &path,
                                BackendChoice::plain(self.model_config.backend),
                            );
                        } else {
                            tracing::info!("directory selected: {:?}", path);
                            self.create_or_pick_backend(path, None);
                        }
                    }
                    OverlayResult::Close => {
                        self.directory_picker.target_host = None;
                    }
                    _ => {
                        self.active_overlay = DaveOverlay::DirectoryPicker;
                    }
                }
                return DaveResponse::default();
            }
            DaveOverlay::SessionPicker { choice } => {
                match ui::session_picker_overlay_ui(&mut self.session_picker, ui) {
                    OverlayResult::ResumeSession {
                        cwd,
                        session_id,
                        title,
                        file_path,
                    } => {
                        // Resumed sessions are always Claude (discovered from JSONL)
                        let claude_session_id = session_id.clone();
                        let sid = self.create_resumed_session_with_cwd(
                            cwd,
                            session_id,
                            title,
                            BackendType::Claude,
                            choice.profile.clone(),
                        );
                        self.pending_archive_convert = Some((file_path, sid, claude_session_id));
                        self.session_picker.close();
                    }
                    OverlayResult::NewSession { cwd } => {
                        tracing::info!(
                            "new session from session picker: {:?} (backend: {:?})",
                            cwd,
                            choice.backend
                        );
                        self.session_picker.close();
                        self.create_session_with_cwd(cwd, choice);
                    }
                    OverlayResult::BackToDirectoryPicker => {
                        self.session_picker.close();
                        self.active_overlay = DaveOverlay::DirectoryPicker;
                    }
                    _ => {
                        self.active_overlay = DaveOverlay::SessionPicker { choice };
                    }
                }
                return DaveResponse::default();
            }
            DaveOverlay::BackendPicker {
                cwd,
                target_host,
                entries,
                mut selected_models,
            } => {
                if let Some(choice) =
                    ui::backend_picker_overlay_ui(&entries, &mut selected_models, ui)
                {
                    tracing::info!(
                        "backend selected: {:?}, profile: {:?}, model: {:?}",
                        choice.backend,
                        choice.profile,
                        choice.model
                    );
                    if let Some(host) = target_host {
                        self.queue_spawn_command(&host, &cwd, choice);
                    } else {
                        self.create_or_resume_session(cwd, choice);
                    }
                } else {
                    self.active_overlay = DaveOverlay::BackendPicker {
                        cwd,
                        target_host,
                        entries,
                        selected_models,
                    };
                }
                return DaveResponse::default();
            }
            DaveOverlay::WorktreeCreator(mut creator) => {
                match ui::worktree_creator_overlay_ui(&mut creator, ui, &self.available_backends) {
                    Some(ui::WorktreeCreatorAction::Created {
                        worktree_path,
                        branch,
                        is_new_branch,
                        backend_type,
                    }) => {
                        match worktree::create_git_worktree(
                            &creator.from_cwd,
                            &worktree_path,
                            &branch,
                            is_new_branch,
                        ) {
                            Ok(()) => {
                                // A worktree off a profile or spec session
                                // keeps its profile and spec while it stays
                                // on the same backend, so its work doesn't
                                // move to the plain backend's account or
                                // lose the spec's tools.
                                let from = self
                                    .session_manager
                                    .get(creator.from_session_id)
                                    .filter(|s| s.backend_type == backend_type);
                                let profile = from.and_then(|s| s.details.profile.clone());
                                let spec = from.and_then(|s| s.details.agent_spec.clone());
                                self.create_session_with_cwd(
                                    worktree_path,
                                    BackendChoice {
                                        backend: backend_type,
                                        profile,
                                        spec,
                                        model: crate::backend::Model::Default,
                                    },
                                );
                            }
                            Err(msg) => {
                                creator.error = Some(msg);
                                self.active_overlay = DaveOverlay::WorktreeCreator(creator);
                            }
                        }
                    }
                    Some(ui::WorktreeCreatorAction::Cancelled) => { /* overlay closes */ }
                    None => {
                        self.active_overlay = DaveOverlay::WorktreeCreator(creator);
                    }
                }

                return DaveResponse::default();
            }
            DaveOverlay::RunConfigEditor(mut editor) => {
                match ui::run_config_editor_overlay_ui(&mut editor, ui) {
                    Some(editor_action) => {
                        let change = editor_action.process(&mut self.run_configs);
                        if let ui::RunConfigChange::Deleted { ref config_id, .. } = change {
                            self.kill_run_config_processes(config_id);
                        }
                        if let Some(sk) =
                            secret_key_bytes(app_ctx.accounts.get_selected_account().keypair())
                        {
                            match change {
                                ui::RunConfigChange::Saved { cwd, config } => {
                                    self.publish_run_config(&config, &cwd, app_ctx.ndb, &sk);
                                }
                                ui::RunConfigChange::Deleted { cwd, config_id } => {
                                    self.publish_run_config_delete(
                                        &config_id,
                                        &cwd,
                                        app_ctx.ndb,
                                        &sk,
                                    );
                                }
                                ui::RunConfigChange::None => {}
                            }
                        }
                    }
                    None => {
                        self.active_overlay = DaveOverlay::RunConfigEditor(editor);
                    }
                }
                return DaveResponse::default();
            }
            DaveOverlay::None => {}
        }

        // Normal routing
        if is_narrow(ui.ctx()) {
            self.narrow_ui(app_ctx, ui)
        } else if self.show_scene {
            self.scene_ui(app_ctx, ui)
        } else {
            self.desktop_ui(app_ctx, ui)
        }
    }

    /// Scene view with RTS-style agent visualization and chat side panel
    fn scene_ui(&mut self, app_ctx: &mut AppContext, ui: &mut egui::Ui) -> DaveResponse {
        let normal_view = self.normal_view();
        let ui::SceneUiResponse {
            response: dave_response,
            action: view_action,
        } = ui::scene_ui(
            &mut self.session_manager,
            &mut self.scene,
            &mut self.scene_layout,
            &mut self.focus_queue,
            &self.model_config,
            self.auto_steal.is_enabled(),
            normal_view,
            &self.run_configs,
            &self.running_session_ids,
            self.rate_limit,
            &self.backend_profiles,
            app_ctx,
            ui,
        );
        // Every frame rather than on the click, so a switch the debounce
        // turned away is saved on a later frame. A no-op once saved.
        self.scene_layout_serializer.try_save(self.scene_layout);

        // Handle view actions
        match view_action {
            SceneViewAction::ToggleToListView => {
                self.show_scene = false;
            }
            SceneViewAction::SpawnAgent => {
                return DaveResponse::new(DaveAction::NewChat);
            }
            SceneViewAction::Rename(id, title) => {
                self.rename_session(id, title);
            }
            SceneViewAction::SelectedSession(id) => {
                self.anchor_focus(id);
            }
            SceneViewAction::None => {}
        }

        dave_response
    }

    /// Desktop layout with sidebar for session list
    fn desktop_ui(&mut self, app_ctx: &mut AppContext, ui: &mut egui::Ui) -> DaveResponse {
        let normal_view = self.normal_view();
        let ui::ListUiResponse {
            response: chat_response,
            session_action,
            toggle_scene,
        } = ui::desktop_ui(
            &mut self.session_manager,
            &self.focus_queue,
            &self.collapse_state,
            &self.model_config,
            self.auto_steal.is_enabled(),
            normal_view,
            &self.run_configs,
            &self.running_session_ids,
            self.rate_limit,
            &self.backend_profiles,
            app_ctx,
            ui,
        );

        if toggle_scene {
            self.show_scene = true;
        }

        if let Some(action) = session_action {
            match action {
                SessionListAction::NewSession => return DaveResponse::new(DaveAction::NewChat),
                SessionListAction::SwitchTo(id) => {
                    self.session_manager.switch_to(id);
                    self.focus_queue.dequeue(id);
                    self.anchor_focus(id);
                }
                SessionListAction::Delete(id) => {
                    self.delete_session(id);
                }
                SessionListAction::Rename(id, new_title) => {
                    self.rename_session(id, new_title);
                }
                SessionListAction::DismissDone(id) => {
                    self.focus_queue.dequeue_done(id);
                    if let Some(session) = self.session_manager.get_mut(id) {
                        if session.indicator == Some(focus_queue::FocusPriority::Done) {
                            session.indicator = None;
                            session.state_dirty = true;
                        }
                    }
                }
                SessionListAction::Duplicate(id) => {
                    self.duplicate_session(id);
                }
                SessionListAction::Reset(id) => {
                    self.clear_session(id);
                }
                SessionListAction::NewWorktree(session_id) => {
                    if let Some((cwd, backend_type)) = self
                        .session_manager
                        .get(session_id)
                        .and_then(|s| s.cwd().cloned().map(|c| (c, s.backend_type)))
                    {
                        self.active_overlay = DaveOverlay::WorktreeCreator(Box::new(
                            ui::WorktreeCreator::new(session_id, cwd, backend_type),
                        ));
                    }
                }
                SessionListAction::DeleteWorktree(session_id) => {
                    if let Some(cwd) = self
                        .session_manager
                        .get(session_id)
                        .and_then(|s| s.cwd().cloned())
                    {
                        self.pending_worktree_removals
                            .push(PendingWorktreeRemoval::spawn(session_id, cwd));
                    }
                }
                SessionListAction::ToggleHostCollapse(hostname) => {
                    self.toggle_host_collapse(&hostname);
                }
                SessionListAction::ToggleProjectCollapse(hostname, root) => {
                    self.toggle_project_collapse(&hostname, &root);
                }
                SessionListAction::ToggleCwdCollapse(hostname, cwd) => {
                    self.toggle_cwd_collapse(&hostname, &cwd);
                }
                SessionListAction::ToggleBoardCollapse(board) => {
                    self.toggle_board_collapse(&board);
                }
                SessionListAction::ToggleEpicCollapse { board, epic } => {
                    self.toggle_epic_collapse(&board, &epic);
                }
                SessionListAction::SetGrouping(grouping) => {
                    self.set_session_grouping(grouping);
                }
                SessionListAction::NewSessionInCwd(hostname, cwd) => {
                    let target_host = if hostname.is_empty() {
                        None
                    } else {
                        Some(hostname)
                    };
                    self.create_or_pick_backend(cwd, target_host);
                }
            }
        }

        chat_response
    }

    /// Narrow/mobile layout - shows either session list or chat
    fn narrow_ui(&mut self, app_ctx: &mut AppContext, ui: &mut egui::Ui) -> DaveResponse {
        let normal_view = self.normal_view();
        let ui::ListUiResponse {
            response: dave_response,
            session_action,
            ..
        } = ui::narrow_ui(
            &mut self.session_manager,
            &self.focus_queue,
            &self.collapse_state,
            &self.model_config,
            self.auto_steal.is_enabled(),
            normal_view,
            &self.run_configs,
            &self.running_session_ids,
            self.rate_limit,
            &self.backend_profiles,
            self.show_session_list,
            app_ctx,
            ui,
        );

        if let Some(action) = session_action {
            match action {
                SessionListAction::NewSession => {
                    self.handle_new_chat();
                    self.show_session_list = false;
                }
                SessionListAction::SwitchTo(id) => {
                    self.session_manager.switch_to(id);
                    self.focus_queue.dequeue(id);
                    self.anchor_focus(id);
                    self.show_session_list = false;
                }
                SessionListAction::Delete(id) => {
                    self.delete_session(id);
                }
                SessionListAction::Rename(id, new_title) => {
                    self.rename_session(id, new_title);
                }
                SessionListAction::DismissDone(id) => {
                    self.focus_queue.dequeue_done(id);
                    if let Some(session) = self.session_manager.get_mut(id) {
                        if session.indicator == Some(focus_queue::FocusPriority::Done) {
                            session.indicator = None;
                            session.state_dirty = true;
                        }
                    }
                }
                SessionListAction::Duplicate(id) => {
                    self.duplicate_session(id);
                    self.show_session_list = false;
                }
                SessionListAction::Reset(id) => {
                    self.clear_session(id);
                    self.show_session_list = false;
                }
                SessionListAction::NewWorktree(session_id) => {
                    if let Some((cwd, backend_type)) = self
                        .session_manager
                        .get(session_id)
                        .and_then(|s| s.cwd().cloned().map(|c| (c, s.backend_type)))
                    {
                        self.active_overlay = DaveOverlay::WorktreeCreator(Box::new(
                            ui::WorktreeCreator::new(session_id, cwd, backend_type),
                        ));
                        self.show_session_list = false;
                    }
                }
                SessionListAction::DeleteWorktree(session_id) => {
                    if let Some(cwd) = self
                        .session_manager
                        .get(session_id)
                        .and_then(|s| s.cwd().cloned())
                    {
                        self.pending_worktree_removals
                            .push(PendingWorktreeRemoval::spawn(session_id, cwd));
                    }
                }
                SessionListAction::ToggleHostCollapse(hostname) => {
                    self.toggle_host_collapse(&hostname);
                }
                SessionListAction::ToggleProjectCollapse(hostname, root) => {
                    self.toggle_project_collapse(&hostname, &root);
                }
                SessionListAction::ToggleCwdCollapse(hostname, cwd) => {
                    self.toggle_cwd_collapse(&hostname, &cwd);
                }
                SessionListAction::ToggleBoardCollapse(board) => {
                    self.toggle_board_collapse(&board);
                }
                SessionListAction::ToggleEpicCollapse { board, epic } => {
                    self.toggle_epic_collapse(&board, &epic);
                }
                SessionListAction::SetGrouping(grouping) => {
                    self.set_session_grouping(grouping);
                }
                SessionListAction::NewSessionInCwd(hostname, cwd) => {
                    let target_host = if hostname.is_empty() {
                        None
                    } else {
                        Some(hostname)
                    };
                    self.create_or_pick_backend(cwd, target_host);
                    self.show_session_list = false;
                }
            }
        }

        dave_response
    }

    /// Get the first pending permission request ID for the active session
    fn first_pending_permission(&self) -> Option<uuid::Uuid> {
        update::first_pending_permission(&self.session_manager)
    }

    /// Check if the first pending permission is a shared question-set prompt
    fn has_pending_question(&self) -> bool {
        update::has_pending_question(&self.session_manager)
    }

    /// The issue the active session works (its `issue_url`), if it has one.
    pub(crate) fn active_issue(&self) -> Option<&str> {
        self.session_manager
            .get_active()
            .and_then(|s| s.details.issue_url.as_deref())
    }

    /// What the active session offers the keys this frame, read live; the
    /// keybindings and the UI tools' availability share it. With no session,
    /// Dave's own mode.
    fn active_offers(&self) -> ActiveOffers {
        let active = self.session_manager.get_active();
        ActiveOffers {
            ai_mode: active.map(|s| s.ai_mode).unwrap_or(self.ai_mode),
            // Normal mode's `S` needs a running turn to stop.
            interruptible: active.is_some_and(update::session_is_interruptible),
            // Normal mode's `s` needs an issue to open.
            has_issue: active.is_some_and(|s| s.details.issue_url.is_some()),
        }
    }

    /// Normal mode as the UI and Dave's UI tools see it, or `None` where
    /// none applies: insert mode, or an overlay over the chat (which ends
    /// normal mode on its next frame). The session's offers are read live, so
    /// a tool called before Dave renders sees the session it acts on.
    pub(crate) fn normal_view(&self) -> Option<NormalView> {
        if !matches!(self.active_overlay, DaveOverlay::None) {
            return None;
        }
        self.normal_mode.view(self.active_offers())
    }

    /// Run the UI tool `name` with `args` (see [`crate::ui_tools`]), as its
    /// key in chrome's keymap does: [begin](ui_tools::begin_call) it on
    /// normal mode, then dispatch its action. A tool that isn't
    /// [available](crate::ui_tools::available) is an error; one that is but
    /// has nothing to act on (`dave_focus_pane` at a hidden session list, the
    /// block cursor in a chat with no blocks) does nothing, like its key.
    pub(crate) fn run_ui_tool(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        egui_ctx: &egui::Context,
    ) -> ToolOutcome {
        let view = self.normal_view();
        let action = match ui_tools::begin_call(&mut self.normal_mode, view, name, args) {
            Ok(Some(action)) => action,
            Ok(None) => return ToolOutcome::Data(serde_json::Value::Null),
            Err(err) => return ToolOutcome::Error(err),
        };
        match self.dispatch_key_action(action, egui_ctx) {
            Some(app_action) => ToolOutcome::Intent(app_action),
            None => ToolOutcome::Data(serde_json::Value::Null),
        }
    }

    /// Check and dispatch keybindings: Esc into normal mode, and the Ctrl
    /// ladder. Normal mode's own keys are chrome's keymap's, which calls
    /// Dave's UI tools before this runs ([`Self::run_ui_tool`]). Called from
    /// render() so that key consumption only happens when Dave is the active
    /// app.
    ///
    /// Returns the [`AppAction`] a key asks chrome to perform, if any.
    pub(crate) fn process_keybindings(&mut self, egui_ctx: &egui::Context) -> Option<AppAction> {
        let has_pending_permission = self.first_pending_permission().is_some();
        let has_pending_question = self.has_pending_question();
        let in_tentative_state = self
            .session_manager
            .get_active()
            .and_then(|s| s.agentic.as_ref())
            .map(|a| a.permission_message_state != crate::session::PermissionMessageState::None)
            .unwrap_or(false);
        // Normal mode's `h` needs the session list on screen, or the scene's
        // map standing in for it: the desktop layout, with no overlay
        // covering it.
        let sessions_shown =
            !is_narrow(egui_ctx) && matches!(self.active_overlay, DaveOverlay::None);
        let keys = KeyContext {
            ai_mode: self.active_offers().ai_mode,
            sessions_shown,
            scene: self.show_scene,
            has_pending_permission,
            has_pending_question,
            in_tentative_state,
            overlay_open: !matches!(self.active_overlay, DaveOverlay::None),
            renaming: egui_ctx.memory(|m| {
                let id = ui::session_list::rename_edit_id();
                m.has_focus(id) || m.had_focus_last_frame(id)
            }),
            has_range: self
                .session_manager
                .get_active()
                .is_some_and(|s| s.chat_range.span().is_some()),
            input_focused: ui::input_focused(egui_ctx, &self.session_manager),
        };
        match check_keybindings(egui_ctx, &mut self.normal_mode, keys) {
            Some(action) => self.dispatch_with_jump(action, egui_ctx),
            // Focus settles every frame, key or not: a request made while
            // normal mode is on waits for it to end.
            None => {
                ui::settle_normal_mode_focus(&mut self.normal_mode, &mut self.session_manager);
                None
            }
        }
    }

    /// Run `key_action`, whether a key or a UI tool asked for it, after
    /// [`NormalMode::after_action`](ui::keybindings::NormalMode::after_action)
    /// has changed the mode: dispatch it, then settle keyboard focus the way
    /// normal mode wants it — held while the mode is on, handed to the
    /// (possibly new) active session's input when it ends.
    pub(crate) fn dispatch_key_action(
        &mut self,
        key_action: KeyAction,
        egui_ctx: &egui::Context,
    ) -> Option<AppAction> {
        let app_action = self.handle_key_action(key_action, egui_ctx);
        ui::settle_normal_mode_focus(&mut self.normal_mode, &mut self.session_manager);
        app_action
    }

    /// Handle a keybinding action, returning the [`AppAction`] it asks chrome
    /// to perform, if any.
    fn handle_key_action(
        &mut self,
        key_action: KeyAction,
        egui_ctx: &egui::Context,
    ) -> Option<AppAction> {
        let backend = crate::spec_runner::SessionBackends::new(&self.backends, &self.spec_runners)
            .for_session(self.session_manager.get_active());
        match ui::handle_key_action(
            key_action,
            &mut self.session_manager,
            &mut self.scene,
            &mut self.focus_queue,
            &self.collapse_state,
            backend,
            self.show_scene,
            self.auto_steal.is_enabled(),
            &mut self.home_session,
            egui_ctx,
        ) {
            KeyActionResult::ToggleView => {
                self.show_scene = !self.show_scene;
            }
            KeyActionResult::PublishInterruptCommand(cmd) => {
                self.pending_interrupt_commands.push(cmd);
            }
            KeyActionResult::CloneAgent => {
                self.clone_active_agent();
            }
            KeyActionResult::NewAgent => {
                self.handle_new_chat();
            }
            KeyActionResult::DeleteSession(id) => {
                self.delete_session(id);
            }
            KeyActionResult::DeleteSessions(ids) => {
                for id in ids {
                    self.delete_session(id);
                }
                // Deleting the active one moved the selection onto its
                // successor; deleting only others leaves it to collect.
                match self.session_manager.active_id() {
                    Some(active) => self.scene.select(active),
                    None => self.scene.clear_selection(),
                }
            }
            KeyActionResult::ClearAgent => {
                if let Some(id) = self.session_manager.active_id() {
                    self.clear_session(id);
                }
            }
            KeyActionResult::SetAutoSteal(new_state) => {
                self.auto_steal = if new_state {
                    focus_queue::AutoStealState::Pending
                } else {
                    focus_queue::AutoStealState::Disabled
                };
            }
            KeyActionResult::PublishPermissionResponse(publish) => {
                self.pending_perm_responses.push(publish);
            }
            KeyActionResult::PublishModeCommand(cmd) => {
                self.pending_mode_commands.push(cmd);
            }
            // Chrome resolves the URI: a `headway:` ref opens its card.
            KeyActionResult::OpenUri(uri) => {
                return Some(AppAction::Open(notedeck::OpenUri::new(uri)));
            }
            KeyActionResult::FocusChatPane => {
                self.normal_mode.after_action(&KeyAction::FocusChatPane);
            }
            KeyActionResult::None => {}
        }
        None
    }

    /// Handle the Send action, including tentative permission states
    fn handle_send_action(&mut self, ctx: &AppContext, ui: &egui::Ui) {
        let backend = crate::spec_runner::SessionBackends::new(&self.backends, &self.spec_runners)
            .for_session(self.session_manager.get_active());
        match ui::handle_send_action(&mut self.session_manager, backend, ui.ctx()) {
            SendActionResult::SendMessage => {
                self.handle_user_send(ctx);
            }
            SendActionResult::NeedsRelayPublish(publish) => {
                self.pending_perm_responses.push(publish);
            }
            SendActionResult::Handled => {}
        }
    }

    /// Handle a UI action from DaveUi
    pub(crate) fn handle_ui_action(
        &mut self,
        action: DaveAction,
        ctx: &mut AppContext,
        ui: &egui::Ui,
    ) -> Option<AppAction> {
        // Intercept NewChat to handle chat vs agentic mode
        if matches!(action, DaveAction::NewChat) {
            self.handle_new_chat();
            return None;
        }

        // Intercept run-app actions — handled here, not in ui::handle_ui_action
        if let DaveAction::Run(run_action) = action {
            use ui::RunAction;
            match run_action {
                RunAction::Launch { config_id } => {
                    if let Some(session) = self.session_manager.get_active() {
                        let session_id = session.id;
                        let cwd = session.cwd().cloned();
                        let cmd = cwd
                            .as_deref()
                            .and_then(|p| self.run_configs.get(p))
                            .and_then(|cfgs| cfgs.iter().find(|rc| rc.id == config_id))
                            .map(|rc| rc.command.clone());
                        match (cwd, cmd) {
                            (Some(cwd), Some(cmd)) => {
                                tracing::trace!(
                                    "RunAction::Launch: spawning `{cmd}` in {}",
                                    cwd.display()
                                );
                                #[cfg(unix)]
                                let mut command = std::process::Command::new("sh");
                                #[cfg(windows)]
                                let mut command = std::process::Command::new("cmd");
                                #[cfg(unix)]
                                command.arg("-c").arg(&cmd);
                                #[cfg(windows)]
                                command.arg("/C").arg(&cmd);
                                command
                                    .current_dir(&cwd)
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::inherit())
                                    .stderr(std::process::Stdio::inherit());
                                #[cfg(unix)]
                                {
                                    use std::os::unix::process::CommandExt;
                                    command.process_group(0);
                                }
                                match command.spawn() {
                                    Ok(child) => {
                                        tracing::info!(
                                            "RunAction::Launch: spawned pid {}",
                                            child.id()
                                        );
                                        self.run_processes
                                            .entry(session_id)
                                            .or_default()
                                            .insert(config_id, child);
                                    }
                                    Err(e) => {
                                        tracing::error!("failed to spawn run command `{cmd}`: {e}");
                                    }
                                }
                            }
                            (cwd, cmd) => {
                                tracing::warn!(
                                    "RunAction::Launch: missing cwd or command (cwd={:?}, has_cmd={})",
                                    cwd,
                                    cmd.is_some()
                                );
                            }
                        }
                    }
                }
                RunAction::Stop { config_id } => {
                    if let Some(session_id) = self.session_manager.active_id() {
                        self.kill_run_process(&session_id, &config_id);
                    }
                }
                RunAction::OpenNew { cwd } => {
                    let suggestions = self.collect_run_config_suggestions(None);
                    self.active_overlay = DaveOverlay::RunConfigEditor(Box::new(
                        RunConfigEditor::new_config(cwd, suggestions),
                    ));
                }
                RunAction::OpenEdit { cwd, config_id } => {
                    let existing = self
                        .run_configs
                        .get(&cwd)
                        .and_then(|cfgs| cfgs.iter().find(|c| c.id == config_id))
                        .cloned();
                    if let Some(config) = existing {
                        let suggestions = self.collect_run_config_suggestions(Some(&config_id));
                        self.active_overlay = DaveOverlay::RunConfigEditor(Box::new(
                            RunConfigEditor::edit_config(cwd, config, suggestions),
                        ));
                    }
                }
            }
            return None;
        }

        let backend = crate::spec_runner::SessionBackends::new(&self.backends, &self.spec_runners)
            .for_session(self.session_manager.get_active());
        match ui::handle_ui_action(
            action,
            &mut self.session_manager,
            backend,
            &mut self.active_overlay,
            &mut self.show_session_list,
            ui.ctx(),
        ) {
            UiActionResult::AppAction(app_action) => Some(app_action),
            UiActionResult::SendAction => {
                self.handle_send_action(ctx, ui);
                None
            }
            UiActionResult::PublishPermissionResponse(publish) => {
                self.pending_perm_responses.push(publish);
                None
            }
            UiActionResult::PublishModeCommand(cmd) => {
                self.pending_mode_commands.push(cmd);
                None
            }
            UiActionResult::PublishInterruptCommand(cmd) => {
                self.pending_interrupt_commands.push(cmd);
                None
            }
            UiActionResult::ToggleAutoSteal => {
                let new_state = crate::update::toggle_auto_steal(
                    &mut self.session_manager,
                    &mut self.scene,
                    self.show_scene,
                    self.auto_steal.is_enabled(),
                    &mut self.home_session,
                );
                self.auto_steal = if new_state {
                    focus_queue::AutoStealState::Pending
                } else {
                    focus_queue::AutoStealState::Disabled
                };
                None
            }
            UiActionResult::NewChat => {
                self.handle_new_chat();
                None
            }
            UiActionResult::FocusQueueNext => {
                crate::update::focus_queue_next(
                    &mut self.session_manager,
                    &mut self.focus_queue,
                    &self.collapse_state,
                    &mut self.scene,
                    self.show_scene,
                );
                None
            }
            UiActionResult::Compact => {
                self.compact_active(&crate::stream_events::HostCtx::from_app(ctx));
                None
            }
            UiActionResult::OpenedSubagent(route) => {
                ctx.navigator.push_route(route);
                None
            }
            UiActionResult::Handled => None,
        }
    }
}
