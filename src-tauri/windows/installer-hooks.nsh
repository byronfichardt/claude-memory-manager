; Extra steps for the Windows (NSIS) installer. Tauri inserts these macros into
; its installer script; see bundle.windows.nsis.installerHooks in
; tauri.windows.conf.json.

; Runs in the uninstaller before the program is deleted.
;
; Takes the app out of Claude Code (hook, MCP server, permission, CLAUDE.md
; section) so that no session is left calling a program that is gone. The
; memories in %USERPROFILE%\.claude-memory-manager are kept; "Uninstall cleanly"
; in the app's Settings is what deletes those.
;
; Skipped while updating: the app is put straight back. When someone installs
; a new version by hand and picks "uninstall before installing", this does run,
; and the app connects itself again the next time it starts.
;
; The "start when I sign in" entry is removed by Tauri's own uninstaller code.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    DetailPrint "Disconnecting from Claude Code..."
    ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --disconnect'
  ${EndIf}
!macroend
