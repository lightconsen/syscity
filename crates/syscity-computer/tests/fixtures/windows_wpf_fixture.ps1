param(
    [Parameter(Mandatory = $true)][string]$StatePath
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName PresentationFramework
Add-Type -AssemblyName PresentationCore
Add-Type -AssemblyName WindowsBase

[System.IO.File]::WriteAllText($StatePath, "")

function Write-FixtureState([string]$Line) {
    [System.IO.File]::AppendAllText($StatePath, "$Line`r`n")
}

$xaml = @"
<Window xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Title="Syscity WPF Fixture Target"
        Width="520" Height="520" Left="80" Top="80"
        WindowStartupLocation="Manual">
  <StackPanel Margin="12">
    <Button x:Name="PressButton" Content="WPF Press Me"
            AutomationProperties.Name="WPF Press Me" Height="30"/>
    <TextBox x:Name="InputField" Text="seed"
             AutomationProperties.Name="WPF Input Field" Height="28"/>
    <ListBox x:Name="SelectionList"
             AutomationProperties.Name="WPF Selection List" Height="90"/>
    <ComboBox x:Name="ExpandCombo"
              AutomationProperties.Name="WPF Expand Combo" Height="28"/>
    <Slider x:Name="RangeSlider"
            AutomationProperties.Name="WPF Range Slider"
            Minimum="0" Maximum="100" Value="25"
            SmallChange="5" LargeChange="20" Height="30"/>
    <ListBox x:Name="ScrollList"
             AutomationProperties.Name="WPF Scroll List" Height="90"/>
  </StackPanel>
</Window>
"@

$window = [System.Windows.Markup.XamlReader]::Load(
    (New-Object System.Xml.XmlNodeReader ([xml]$xaml)))

$press = $window.FindName("PressButton")
$inputField = $window.FindName("InputField")
$selectionList = $window.FindName("SelectionList")
$expandCombo = $window.FindName("ExpandCombo")
$rangeSlider = $window.FindName("RangeSlider")
$scrollList = $window.FindName("ScrollList")

$script:pressCount = 0
$press.Add_Click({
    $script:pressCount += 1
    Write-FixtureState "wpf_press count=$($script:pressCount)"
})
$inputField.Add_GotKeyboardFocus({
    Write-FixtureState "wpf_focus input"
})

$selectionList.SelectionMode = [System.Windows.Controls.SelectionMode]::Extended
foreach ($name in @("WPF Item One", "WPF Item Two")) {
    $item = New-Object System.Windows.Controls.ListBoxItem
    $item.Content = $name
    [System.Windows.Automation.AutomationProperties]::SetName($item, $name)
    [void]$selectionList.Items.Add($item)
}

[void]$expandCombo.Items.Add("Closed")
[void]$expandCombo.Items.Add("Open")
$expandCombo.SelectedIndex = 0
$expandCombo.Add_DropDownOpened({
    Write-FixtureState "wpf_expand opened"
})
$expandCombo.Add_DropDownClosed({
    Write-FixtureState "wpf_expand collapsed"
})

$script:rangeSlider = $rangeSlider
$rangeSlider.Add_ValueChanged({
    Write-FixtureState "wpf_range value=$($script:rangeSlider.Value)"
})

for ($i = 0; $i -lt 30; $i++) {
    [void]$scrollList.Items.Add("WPF Row $i")
}

$window.Add_Loaded({
    Write-FixtureState "wpf_ready pid=$PID"
})

$app = New-Object System.Windows.Application
$app.Run($window) | Out-Null
