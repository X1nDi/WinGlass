param(
  [Parameter(Mandatory = $true)]
  [ValidateSet('Read', 'Set')]
  [string] $Mode,
  [string] $Target,
  [bool] $Pinned
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$shell = New-Object -ComObject Shell.Application

function Get-ShellItem([string] $target) {
  if ($target.StartsWith('shell:AppsFolder\', [StringComparison]::OrdinalIgnoreCase)) {
    $folder = $shell.Namespace('shell:AppsFolder')
    if ($null -eq $folder) { return $null }
    return $folder.ParseName($target.Substring('shell:AppsFolder\'.Length))
  }
  $folder = $shell.Namespace([IO.Path]::GetDirectoryName($target))
  if ($null -eq $folder) { return $null }
  return $folder.ParseName([IO.Path]::GetFileName($target))
}

function Get-StartPins {
  $extension = if ([Environment]::OSVersion.Version.Build -ge 22000) { 'json' } else { 'xml' }
  $layoutPath = Join-Path $env:TEMP ("winglass-start-layout-{0}.{1}" -f [Guid]::NewGuid().ToString('N'), $extension)
  try {
    Export-StartLayout -Path $layoutPath
    $layout = Get-Content -LiteralPath $layoutPath -Raw -Encoding UTF8
  } finally {
    if (Test-Path -LiteralPath $layoutPath) { Remove-Item -LiteralPath $layoutPath -Force }
  }

  $entries = @()
  try {
    $json = $layout | ConvertFrom-Json
    if ($null -ne $json.pinnedList) { $entries = @($json.pinnedList) }
  } catch {
    [xml] $xml = $layout
    $entries = @($xml.SelectNodes('//@*') | Where-Object { $_.Name -in @('DesktopApplicationLinkPath', 'DesktopApplicationID', 'AppUserModelID') } | ForEach-Object {
      [pscustomobject]@{ ($_.Name) = $_.Value }
    })
  }

  $pins = foreach ($entry in $entries) {
    $desktopLink = $entry.desktopAppLink
    if ([string]::IsNullOrWhiteSpace($desktopLink)) { $desktopLink = $entry.DesktopApplicationLinkPath }
    $appId = $entry.packagedAppId
    if ([string]::IsNullOrWhiteSpace($appId)) { $appId = $entry.desktopAppId }
    if ([string]::IsNullOrWhiteSpace($appId)) { $appId = $entry.DesktopApplicationID }
    if ([string]::IsNullOrWhiteSpace($appId)) { $appId = $entry.AppUserModelID }

    if (-not [string]::IsNullOrWhiteSpace($desktopLink)) {
      $target = [Environment]::ExpandEnvironmentVariables($desktopLink)
    } elseif (-not [string]::IsNullOrWhiteSpace($appId)) {
      $target = "shell:AppsFolder\$appId"
    } else {
      continue
    }

    $item = Get-ShellItem $target
    $name = if ($null -ne $item -and -not [string]::IsNullOrWhiteSpace($item.Name)) { $item.Name } else { [IO.Path]::GetFileNameWithoutExtension($target) }
    [pscustomobject]@{ target = $target; name = $name; iconKey = $target }
  }
  ConvertTo-Json -InputObject @($pins) -Compress
}

if ($Mode -eq 'Read') {
  Get-StartPins
  exit 0
}

$item = Get-ShellItem $Target
if ($null -eq $item) { throw 'Application was not found in the Windows shell' }
$label = if ($Pinned) { '^(Pin to Start|Закрепить в меню .Пуск.)$' } else { '^(Unpin from Start|Открепить от меню .Пуск.)$' }
$action = $item.Verbs() | Where-Object { $_.Name.Replace('&', '').Trim() -match $label } | Select-Object -First 1
if ($action) {
  $action.DoIt()
} else {
  $verb = if ($Pinned) { 'pintostartscreen' } else { 'unpinfromstart' }
  $item.InvokeVerb($verb)
}

# InvokeVerb provides no result. Exported layout is the authoritative confirmation that Explorer
# applied the request, allowing the caller to show an actionable error instead of a false success.
for ($attempt = 0; $attempt -lt 2; $attempt++) {
  Start-Sleep -Milliseconds 250
  # Windows PowerShell 5.1 emits the JSON array as one object. Enumerate
  # individual pins before testing their target paths.
  $pins = Get-StartPins | ConvertFrom-Json
  $found = $pins | Where-Object {
    if ($_.target -ieq $Target) { return $true }
    if ($Target.EndsWith('.exe', [StringComparison]::OrdinalIgnoreCase) -and $_.target.EndsWith('.lnk', [StringComparison]::OrdinalIgnoreCase)) {
      $shortcut = Get-ShellItem $_.target
      return $null -ne $shortcut -and $shortcut.GetLink.Path -ieq $Target
    }
    return $false
  }
  if ($Pinned -eq (@($found).Count -gt 0)) { exit 0 }
  if (!$Pinned -and $action -and $attempt -eq 0) {
    $item.InvokeVerb('unpinfromstart')
  }
}
throw 'Windows did not apply the Start-menu change.'
