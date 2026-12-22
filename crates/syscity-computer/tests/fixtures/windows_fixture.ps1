param(
    [Parameter(Mandatory = $true)][string]$StatePath,
    [switch]$Cover
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class SyscityFixtureWin32 {
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
}
"@

$script:StatePath = $StatePath
[System.IO.File]::WriteAllText($script:StatePath, "")
$script:PressCount = 0
$script:SecondaryCount = 0
$script:DragDown = $false

function Write-FixtureState([string]$Line) {
    [System.IO.File]::AppendAllText($script:StatePath, "$Line`r`n")
}

if ($Cover) {
    $coverForm = New-Object System.Windows.Forms.Form
    $coverForm.Text = "Syscity Win Fixture Cover"
    $coverForm.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
    $coverForm.Location = New-Object System.Drawing.Point(20, 20)
    $coverForm.Size = New-Object System.Drawing.Size(720, 680)
    $coverForm.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
    $coverForm.ShowInTaskbar = $false
    $coverForm.TopMost = $true
    $coverForm.BackColor = [System.Drawing.Color]::White
    $handle = $coverForm.Handle
    # SW_SHOWNOACTIVATE: cover the target without stealing foreground focus.
    [void][SyscityFixtureWin32]::ShowWindow($handle, 4)
    Write-FixtureState "cover_ready pid=$PID"
    [System.Windows.Forms.Application]::Run()
    exit 0
}

$script:form = New-Object System.Windows.Forms.Form
$form = $script:form
$form.Text = "Syscity Win Fixture Target"
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Location = New-Object System.Drawing.Point(40, 40)
$form.Size = New-Object System.Drawing.Size(640, 600)
$form.BackColor = [System.Drawing.Color]::WhiteSmoke

$pressButton = New-Object System.Windows.Forms.Button
$pressButton.Text = "Press Me"
$pressButton.AccessibleName = "Press Me"
$pressButton.Location = New-Object System.Drawing.Point(20, 20)
$pressButton.Size = New-Object System.Drawing.Size(140, 34)
$script:pressButton = $pressButton
$pressButton.Add_Click({
    $script:PressCount += 1
    $script:countLabel.Text = "count=$($script:PressCount)"
    Write-FixtureState "press count=$($script:PressCount)"
})

$renameButton = New-Object System.Windows.Forms.Button
$renameButton.Text = "Rename Target"
$renameButton.AccessibleName = "Rename Target"
$renameButton.Location = New-Object System.Drawing.Point(180, 20)
$renameButton.Size = New-Object System.Drawing.Size(150, 34)
$renameButton.Add_Click({
    $script:pressButton.Text = "Press Me Changed"
    $script:pressButton.AccessibleName = "Press Me Changed"
    Write-FixtureState "rename label=Press Me Changed"
})

$countLabel = New-Object System.Windows.Forms.Label
$countLabel.Text = "count=0"
$countLabel.AccessibleName = "Count Label"
$countLabel.Location = New-Object System.Drawing.Point(20, 66)
$countLabel.Size = New-Object System.Drawing.Size(220, 24)
$script:countLabel = $countLabel

$inputField = New-Object System.Windows.Forms.TextBox
$inputField.Text = "seed"
$inputField.AccessibleName = "Input Field"
$inputField.Location = New-Object System.Drawing.Point(20, 100)
$inputField.Size = New-Object System.Drawing.Size(320, 26)
$script:inputField = $inputField
$inputField.Add_TextChanged({
    Write-FixtureState "text=$($script:inputField.Text)"
})
$inputField.Add_GotFocus({
    Write-FixtureState "focus input"
})

$passwordField = New-Object System.Windows.Forms.TextBox
$passwordField.UseSystemPasswordChar = $true
$passwordField.Text = "secret"
$passwordField.AccessibleName = "Password Field"
$passwordField.Location = New-Object System.Drawing.Point(20, 138)
$passwordField.Size = New-Object System.Drawing.Size(320, 26)
$passwordField.Add_TextChanged({
    Write-FixtureState "password_changed"
})

$dragPanel = New-Object System.Windows.Forms.Panel
$dragPanel.AccessibleName = "Drag Area"
$dragPanel.BackColor = [System.Drawing.Color]::LightSteelBlue
$dragPanel.Location = New-Object System.Drawing.Point(20, 184)
$dragPanel.Size = New-Object System.Drawing.Size(320, 60)
$dragPanel.Add_MouseDown({
    $script:DragDown = $true
    Write-FixtureState "mouse_down"
})
$dragPanel.Add_MouseMove({
    if ($script:DragDown) {
        Write-FixtureState "mouse_dragged"
    }
})
$dragPanel.Add_MouseUp({
    if ($script:DragDown) {
        $script:DragDown = $false
        Write-FixtureState "mouse_up"
    }
})

$toggleOption = New-Object System.Windows.Forms.CheckBox
$toggleOption.Text = "Toggle Option"
$toggleOption.AccessibleName = "Toggle Option"
$toggleOption.Location = New-Object System.Drawing.Point(20, 252)
$toggleOption.Size = New-Object System.Drawing.Size(200, 24)
$script:toggleOption = $toggleOption
$toggleOption.Add_CheckedChanged({
    $state = if ($script:toggleOption.Checked) { "true" } else { "false" }
    Write-FixtureState "toggle checked=$state"
})


$selectionList = New-Object System.Windows.Forms.ListBox
$selectionList.AccessibleName = "Selection List"
$selectionList.Location = New-Object System.Drawing.Point(20, 300)
$selectionList.Size = New-Object System.Drawing.Size(180, 90)
$selectionList.SelectionMode = [System.Windows.Forms.SelectionMode]::MultiExtended
[void]$selectionList.Items.Add("Item One")
[void]$selectionList.Items.Add("Item Two")
$script:selectionList = $selectionList

$expandMenu = New-Object System.Windows.Forms.MenuStrip
$expandMenu.AccessibleName = "Expand Menu"
$expandMenu.Location = New-Object System.Drawing.Point(220, 300)
$expandMenu.Size = New-Object System.Drawing.Size(180, 32)
$menuRoot = New-Object System.Windows.Forms.ToolStripMenuItem
$menuRoot.Text = "Menu Root"
$menuRoot.AccessibleName = "Menu Root"
$menuChild = New-Object System.Windows.Forms.ToolStripMenuItem
$menuChild.Text = "Menu Child"
[void]$menuRoot.DropDownItems.Add($menuChild)
[void]$expandMenu.Items.Add($menuRoot)
$menuRoot.Add_DropDownOpened({
    Write-FixtureState "expand opened"
})
$menuRoot.Add_DropDownClosed({
    Write-FixtureState "expand collapsed"
})
$script:expandMenu = $expandMenu
$script:menuRoot = $menuRoot

$rangeSlider = New-Object System.Windows.Forms.TrackBar
$rangeSlider.AccessibleName = "Range Slider"
$rangeSlider.Location = New-Object System.Drawing.Point(20, 405)
$rangeSlider.Size = New-Object System.Drawing.Size(300, 45)
$rangeSlider.Minimum = 0
$rangeSlider.Maximum = 100
$rangeSlider.SmallChange = 5
$rangeSlider.LargeChange = 20
$rangeSlider.TickFrequency = 5
$rangeSlider.Value = 25
$rangeSlider.Add_ValueChanged({
    Write-FixtureState "range value=$($script:rangeSlider.Value)"
})
$script:rangeSlider = $rangeSlider

$scrollList = New-Object System.Windows.Forms.ListBox
$scrollList.AccessibleName = "Scroll List"
$scrollList.Location = New-Object System.Drawing.Point(340, 300)
$scrollList.Size = New-Object System.Drawing.Size(260, 90)
for ($i = 0; $i -lt 40; $i++) {
    [void]$scrollList.Items.Add("Row $i")
}
$scrollList.Add_SelectedIndexChanged({
    Write-FixtureState "scroll selection index=$($script:scrollList.SelectedIndex)"
})
$script:scrollList = $scrollList

$form.Controls.AddRange(@(
    $pressButton, $renameButton, $countLabel, $inputField, $passwordField, $dragPanel,
    $toggleOption, $selectionList, $expandMenu, $rangeSlider, $scrollList
))

$secondary = New-Object System.Windows.Forms.Form
$secondary.Text = "Syscity Win Fixture Secondary"
$secondary.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$secondary.Location = New-Object System.Drawing.Point(700, 40)
$secondary.Size = New-Object System.Drawing.Size(260, 160)
$secondary.BackColor = [System.Drawing.Color]::WhiteSmoke
$secondaryButton = New-Object System.Windows.Forms.Button
$secondaryButton.Text = "Secondary Button"
$secondaryButton.AccessibleName = "Secondary Button"
$secondaryButton.Location = New-Object System.Drawing.Point(20, 20)
$secondaryButton.Size = New-Object System.Drawing.Size(160, 34)
$secondaryButton.Add_Click({
    $script:SecondaryCount += 1
    Write-FixtureState "secondary count=$($script:SecondaryCount)"
})
$secondary.Controls.Add($secondaryButton)
$secondary.Add_Shown({ Write-FixtureState "secondary_shown" })
$secondary.Add_FormClosed({ Write-FixtureState "secondary_closed" })
$script:secondary = $secondary

$form.Add_Shown({
    $script:form.Activate()
    [SyscityFixtureWin32]::SetForegroundWindow($script:form.Handle) | Out-Null
    [SyscityFixtureWin32]::BringWindowToTop($script:form.Handle) | Out-Null
    Write-FixtureState "ready pid=$PID"
    $script:secondary.Show()
})

[System.Windows.Forms.Application]::Run($script:form)
