$brief = Get-Content -Raw .\WINDOWS-TASK.md
claude -p $brief --permission-mode acceptEdits --allowedTools Read,Write,Edit,Glob,Grep,Bash 2>&1 | Tee-Object -FilePath claude-task-output.txt
