# S5 step 3: write escape sequences directly. Clear screen, home, draw a box
# with line-drawing characters, then position the cursor and overwrite part
# of the box (a repaint), then move below it. ASCII-only source: the box
# characters are built from code points.
$e = [char]27
$h = [string][char]0x2500; $v = [string][char]0x2502
$tl = [string][char]0x250C; $tr = [string][char]0x2510; $bl = [string][char]0x2514; $br = [string][char]0x2518
$out = "$e[2J$e[H"
$out += $tl + ($h * 18) + $tr + "`r`n"
$out += $v + (' ' * 18) + $v + "`r`n"
$out += $v + '  first paint      ' + $v + "`r`n"
$out += $bl + ($h * 18) + $br + "`r`n"
$out += "$e[3;4H" + 'REPAINTED'
$out += "$e[2;2H$e[7m" + ' inverse ' + "$e[0m"
$out += "$e[6;1H"
[Console]::Write($out)