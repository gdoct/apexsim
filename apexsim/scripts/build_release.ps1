<#
.SYNOPSIS
    Build every part of ApexSim and assemble a publishable release package.

.DESCRIPTION
    Runs the whole pipeline front to back and lays the results out as a folder
    a player can unzip and run:

        1. preflight  - the car and track data the build consumes must exist
        2. server     - cargo build --release -> apexsim-server.exe
        3. props      - ApexPropImport, the authored prop kit into /Game/Props
        4. tracks     - scripts/build_track_levels.ps1: dress, export,
                        previews and the shared track materials; every circuit ships as data the game
                        builds at runtime (apexsim-content/docs/track-pipeline.md),
                        not as a level
                        track picker has names, metadata and preview art
        5. client     - scripts/build_game_standalone.ps1 (BuildCookRun)
        6. assemble   - server binary, server.toml and the content the server
                        reads at runtime, showcase.yml for both sides, plus
                        the launcher and a manifest
        7. pack       - the default cars and circuits outside the starter
                        set, into apexsim-content-<Version>.acp beside the
                        package folder
        8. zip        - the package folder as apexsim-<Version>.zip (not
                        with -NoZip)

    The output lands under artifacts/, which .gitignore already excludes, so
    nothing here is ever committed:

        artifacts/release/ApexSim-<Version>-Win64/   the release itself
        artifacts/release/apexsim-<Version>.zip      that folder, to upload
        artifacts/release/apexsim-content-<Version>.acp
                                                     the content pack, a
                                                     separate download

    A release ships the starter set (../apexsim-content/starter.yml): its
    cars and circuits installed. The rest of apexsim-content's default cars
    and circuits go beside them as one loose content pack,
    apexsim-content-<Version>.acp (apexsim-content/docs/packs.md), downloaded
    apart from the zip, that the launcher's Manage content >
    Install pack... installs into the custom/ folders. -AllContent installs
    every car and circuit and makes no pack. No showcase or track guide
    ships: the game and the server make their own from showcase.yml and the
    content (docs/game/spectator.md, apexsim-content/docs/track-guide.md).

        artifacts/release/ApexSim-<Version>-Win64/
            launcher.exe        the launcher (launcher/): checks the install,
                                then launches, configures or manages content
            Tools/importer/     the Assetto Corsa importers (Python, run by
                                the launcher)
            README.txt
            LICENSE
            release.json        version, commit, configuration, contents
            unblock.txt         every .exe and .dll, relative to the root: the
                                launcher clears their mark of the web
            Game/               the packaged client + settings.sample.yml
            Game/Tracks/        every shipped circuit as its export (.uescene.json
                                + .uemesh) and preview (.png), built by the
                                game when it is raced
            Game/Cars/          every shipped car as its car.toml, GLBs and livery
                                logos, built by the game when it is drawn
            Game/Wheels/        the class wheels the cars name, the pack's too
            Game/Drivers/portraits/  the pictures a driver profile picks from
            Game/Audio/radio/   the spotter's and the engineer's voice lines
            Game/Hud/           the HUD's components (default/, and custom/
                                for the player's own), drawn from files
            Game/showcase.yml   the list the game renders the AI races the
                                menu plays from (docs/game/spectator.md), on
                                Server/content's tracks and cars
            Server/             apexsim-server.exe + apexsim-replay.exe +
                                server.toml + server.md (how to start it by
                                hand) + content/ + showcase.yml (the same
                                list, rendered into showcase/ at startup)

    Every stage can be skipped so a broken piece does not block the rest; a
    skipped stage still has to find the output it would have produced, or the
    run aborts rather than shipping a package with a hole in it.

.PARAMETER Version
    Version stamped on the folder, the zip, the pack and release.json. Defaults to
    ProjectVersion in game-unreal/Config/DefaultGame.ini.

.PARAMETER Configuration
    Client build configuration. Shipping is the default for a release;
    Development is useful when you want the console and logs.

.PARAMETER EngineRoot
    Unreal Engine install directory (the folder containing Engine/). Falls back
    to $env:UE, $env:UE_ROOT, the registry entry for the .uproject's
    EngineAssociation, and then the default launcher install locations.

.PARAMETER OutputDirectory
    Directory that receives the versioned release folder, its zip and the
    content pack. Defaults to artifacts/release.

.PARAMETER BuildEditor
    Compile the ApexSimEditor target before baking tracks. Needed after C++
    changes under game-unreal/Source; skip it for a content-only release.

.PARAMETER NoZip
    Leave the package as a folder: make no <OutputDirectory>/apexsim-<Version>.zip.

.PARAMETER SkipServer
    Reuse the apexsim-server.exe already in server/server/target/release.

.PARAMETER SkipLauncher
    Reuse launcher\out\launcher.exe instead of building the launcher (launcher\build.bat,
    which needs MSVC). It is copied to the release root as launcher.exe.

.PARAMETER SkipProps
    Reuse the prop kit already imported under game-unreal/Content/Props.

.PARAMETER SkipTracks
    Reuse the exports and previews already under apexsim-content/build/tracks and
    the track materials already baked.

.PARAMETER AllContent
    Ship every car and circuit under apexsim-content (default\) installed, not
    only the starter set, and make no content pack.

.PARAMETER NoContentPack
    Make no apexsim-content-<Version>.acp: the release bakes and ships the starter set
    alone.

.PARAMETER IncludeCustomTracks
    Also ship the tracks in apexsim-content\tracks\custom (server YAML and sidecars,
    client export). Off by default: that folder is the player's own, and may
    hold circuits converted from content that must not be redistributed.

.PARAMETER IncludeCustomCars
    Also ship the cars in apexsim-content\cars\custom (car.toml for the server,
    car.toml and the files it names for the client). Off by default, for the
    same reason as -IncludeCustomTracks.

.PARAMETER SkipClient
    Reuse a packaged client instead of running BuildCookRun. Uses the build
    already staged in this release's Game/ folder if present, otherwise falls
    back to -ClientArtifactDirectory (the output of build_game_standalone.ps1).
    Handy while the Unreal client is mid-refactor and will not compile.

.PARAMETER ClientArtifactDirectory
    Fallback client build for -SkipClient when the release folder does not
    already have one staged. Defaults to artifacts\ApexSim-Win64\Windows, the
    default output of build_game_standalone.ps1.

.EXAMPLE
    ./scripts/build_release.ps1
    Full pipeline, Shipping client, ready-to-upload zip and content pack. The launcher is built as launcher.exe.

.EXAMPLE
    ./scripts/build_release.ps1 -SkipTracks -Configuration Development
    Rebuild the server and client only, against the content already imported.
#>
[CmdletBinding()]
param(
    [string]$Version,
    [ValidateSet('DebugGame', 'Development', 'Shipping', 'Test')]
    [string]$Configuration = 'Shipping',
    [string]$EngineRoot,
    [string]$OutputDirectory,
    [switch]$BuildEditor,
    [switch]$NoZip,
    [switch]$SkipServer,
    [switch]$SkipLauncher,
    [switch]$SkipProps,
    [switch]$SkipTracks,
    [switch]$AllContent,
    [switch]$NoContentPack,
    [switch]$IncludeCustomTracks,
    [switch]$IncludeCustomCars,
    [switch]$SkipClient,
    [string]$ClientArtifactDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot     = Split-Path -Parent $PSScriptRoot
$ContentRoot  = [IO.Path]::GetFullPath((Join-Path $RepoRoot '..\apexsim-content'))
$ToolsDir     = Join-Path $ContentRoot 'tools'
$Uproject     = Join-Path $RepoRoot 'game-unreal\ApexSim.uproject'
$CarsDir      = Join-Path $ContentRoot 'cars'
$ExportDir    = Join-Path $ContentRoot 'build\tracks'
$MaterialsDir = Join-Path $RepoRoot 'game-unreal\Content\Materials\Track'
$CarMaterialsDir = Join-Path $RepoRoot 'game-unreal\Content\Materials\Car'
$WheelsDir    = Join-Path $ContentRoot 'wheels'
$PropsSrcDir  = Join-Path $ContentRoot 'props'
$PropsDir     = Join-Path $RepoRoot 'game-unreal\Content\Props'
$ServerExe    = Join-Path $RepoRoot 'server\server\target\release\apexsim-server.exe'
$ReplayExe    = Join-Path $RepoRoot 'server\server\target\release\apexsim-replay.exe'
$LauncherDir  = Join-Path $RepoRoot 'launcher'
$LauncherExe  = Join-Path $LauncherDir 'out\launcher.exe'
if (-not $ClientArtifactDirectory) {
    $ClientArtifactDirectory = Join-Path $RepoRoot 'artifacts\ApexSim-Win64\Windows'
}

. (Join-Path $PSScriptRoot 'lib\ApexEngine.ps1')
. (Join-Path $ToolsDir 'lib\ApexCars.ps1')
. (Join-Path $ToolsDir 'lib\ApexTracks.ps1')
. (Join-Path $ToolsDir 'lib\ApexStarter.ps1')
# The starter set this release ships, or $null with -AllContent.
$Starter      = if ($AllContent) { $null } else { Get-ApexStarterSet -ContentRoot $ContentRoot }
$StarterCars  = if ($Starter) { $Starter.Cars } else { $null }

function Write-Step {
    param([string]$Message)
    Write-Host ''
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Detail {
    param([string]$Message)
    Write-Host "    $Message" -ForegroundColor DarkGray
}

# Runs $Exe from $WorkingDir and turns a non-zero exit code into a terminating
# error, so a failed stage never silently feeds a stale one downstream.
function Invoke-Tool {
    param(
        [string]$Exe,
        [string[]]$Arguments,
        [string]$WorkingDir = $RepoRoot,
        [string]$What,
        # Drop the tool's stdout (a JSON report; its progress is on stderr).
        [switch]$Quiet
    )

    Write-Detail "$Exe $($Arguments -join ' ')"
    Push-Location $WorkingDir
    try {
        if ($Quiet) { & $Exe @Arguments | Out-Null } else { & $Exe @Arguments }
        $code = $LASTEXITCODE
    }
    finally {
        Pop-Location
    }
    if ($code -ne 0) {
        throw "$What failed with exit code $code"
    }
}

function Format-Size {
    param([double]$Bytes)
    if ($Bytes -ge 1GB) { return '{0:N1} GB' -f ($Bytes / 1GB) }
    return '{0:N0} MB' -f ($Bytes / 1MB)
}

function Write-TextFile {
    param([string]$Path, [string]$Content)
    [IO.File]::WriteAllText($Path, $Content, (New-Object Text.UTF8Encoding($false)))
}

function Test-Command {
    param([string]$Name)
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}

# Both return an array PowerShell will unroll to $null when empty, so callers
# wrap the call in @() before touching .Count.
# The cars this release ships: the starter set's from apexsim-content\cars\default
# (all of them with -AllContent), plus apexsim-content\cars\custom with
# -IncludeCustomCars.
function Get-CarFiles {
    if (-not (Test-Path $CarsDir)) { return @() }
    return @(Get-ApexCarTomls -CarsDir $CarsDir -DefaultOnly:(-not $IncludeCustomCars) -Only $StarterCars)
}

# The circuits this release ships: the starter set's from
# apexsim-content\tracks\default (all of them with -AllContent), plus
# apexsim-content\tracks\custom with -IncludeCustomTracks.
function Get-TrackFiles {
    $default = [IO.Path]::GetFullPath((Join-Path $ContentRoot 'tracks\default')).TrimEnd('\') + '\'
    return @(Get-ApexTrackFiles -ContentRoot $ContentRoot -DefaultOnly:(-not $IncludeCustomTracks) | Where-Object {
            -not $Starter -or
            -not $_.FullName.StartsWith($default, [StringComparison]::OrdinalIgnoreCase) -or
            ($Starter.Tracks -contains $_.BaseName)
        })
}

# What the content pack carries: the default cars and circuits the starter set
# leaves out. Nothing with -AllContent, which installs them all, or with
# -NoContentPack, and never custom\ content.
function Get-PackCarFiles {
    if (-not $Starter -or $NoContentPack -or -not (Test-Path $CarsDir)) { return @() }
    return @(Get-ApexCarTomls -CarsDir $CarsDir -DefaultOnly | Where-Object { $StarterCars -notcontains $_.Directory.Name })
}

function Get-PackTrackFiles {
    if (-not $Starter -or $NoContentPack) { return @() }
    return @(Get-ApexTrackFiles -ContentRoot $ContentRoot -DefaultOnly | Where-Object { $Starter.Tracks -notcontains $_.BaseName })
}

function Get-TrackFolderText {
    if ($IncludeCustomTracks) { return 'apexsim-content\tracks\default and apexsim-content\tracks\custom' }
    return 'apexsim-content\tracks\default'
}

# Tracks, shipped or packed, whose runtime export (manifest and mesh blob) is
# not on disk.
function Get-MissingExports {
    return @(@(Get-TrackFiles) + @(Get-PackTrackFiles) | ForEach-Object { $_.BaseName } | Where-Object {
        -not (Test-Path (Join-Path $ExportDir "$_.uescene.json")) -or
        -not (Test-Path (Join-Path $ExportDir "$_.uemesh"))
    })
}

# One track's runtime export into $Destination: manifest, blob and the
# catalog preview beside each other, as the game looks for them. Returns
# whether it had a preview.
function Copy-TrackExport {
    param([string]$Stem, [string]$Destination)
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    foreach ($file in @("$Stem.uescene.json", "$Stem.uemesh")) {
        Copy-Item -LiteralPath (Join-Path $ExportDir $file) -Destination $Destination -Force
    }
    # An imported circuit's textures (apexsim-content/tools/ac_import.py; only with
    # -IncludeCustomTracks) sit in a folder beside its manifest.
    $textures = Join-Path $ExportDir "$Stem.textures"
    if (Test-Path -LiteralPath $textures) {
        Copy-Item -LiteralPath $textures -Destination (Join-Path $Destination "$Stem.textures") -Recurse -Force
    }
    $preview = Join-Path $ExportDir "previews\$Stem.png"
    if (-not (Test-Path -LiteralPath $preview)) { return $false }
    Copy-Item -LiteralPath $preview -Destination (Join-Path $Destination "$Stem.png") -Force
    return $true
}

# The runtime tracks in Game\Tracks.
function Copy-RuntimeTracks {
    param([string]$Destination)
    if (Test-Path $Destination) { Remove-Item -LiteralPath $Destination -Recurse -Force }
    $noPreview = [Collections.Generic.List[string]]::new()
    foreach ($track in Get-TrackFiles) {
        if (-not (Copy-TrackExport -Stem $track.BaseName -Destination $Destination)) { $noPreview.Add($track.BaseName) }
    }
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    if ($noPreview.Count -gt 0) {
        Write-Warning ("no preview for: {0} (run build_track_catalog.py; the picker shows placeholder art)" -f ($noPreview -join ', '))
    }
}

# ---------------------------------------------------------------------------
# Preflight
#
# Everything downstream is expensive, so the content the pipeline consumes is
# checked first and the run aborts with one list of what is missing rather
# than failing halfway through a long cook.
# ---------------------------------------------------------------------------
function Invoke-Preflight {
    $problems = [System.Collections.Generic.List[string]]::new()

    if (-not (Test-Path $Uproject)) {
        $problems.Add("no Unreal project at $Uproject")
    }
    if (-not (Test-Path (Join-Path $RepoRoot 'server\server\Cargo.toml'))) {
        $problems.Add("no Rust server at $(Join-Path $RepoRoot 'server\server')")
    }

    $cars = @(Get-CarFiles)
    if ($cars.Count -eq 0) {
        $problems.Add("no car data: expected at least one car.toml under $CarsDir")
    }
    else {
        # The game builds every car from these files; one it cannot find is a
        # car drawn as nothing, or without its wheels. The shipped cars and
        # the pack's are every default car between them.
        $only = if ($NoContentPack) { $StarterCars } else { $null }
        foreach ($problem in @(Test-ApexCars -CarsDir $CarsDir -WheelsDir $WheelsDir -DefaultOnly:(-not $IncludeCustomCars) -Only $only)) {
            $problems.Add("car data: $problem")
        }
    }

    $tracks = @(Get-TrackFiles)
    if ($tracks.Count -eq 0) {
        $problems.Add("no track data: expected at least one .yaml under $(Get-TrackFolderText)")
    }
    else {
        # The catalog is keyed by track_id. Without one the server mints a
        # fresh UUID on every start, so no picker row can ever match and the
        # circuit ships nameless and previewless; the pack's installer
        # refuses a track without one.
        $unidentified = @(@($tracks) + @(Get-PackTrackFiles) | Where-Object {
            -not (Select-String -LiteralPath $_.FullName -Pattern '^\s*track_id\s*:\s*\S' -Quiet)
        } | ForEach-Object { $_.BaseName })
        if ($unidentified.Count -gt 0) {
            $problems.Add("track(s) without a track_id, which the catalog needs: $($unidentified -join ', ')")
        }
    }

    if ($SkipLauncher -and -not (Test-Path $LauncherExe)) {
        $problems.Add("-SkipLauncher, but there is no launcher at $LauncherExe (run launcher\build.bat)")
    }
    if (-not $SkipLauncher -and -not (Test-Path (Join-Path $LauncherDir 'build.bat'))) {
        $problems.Add("no launcher source at $LauncherDir; pass -SkipLauncher to build without it")
    }

    if (-not $SkipServer -and -not (Test-Command 'cargo')) {
        $problems.Add('cargo is not on PATH; install Rust or pass -SkipServer')
    }
    if ($SkipServer -and -not (Test-Path $ServerExe)) {
        $problems.Add("-SkipServer, but there is no prebuilt server at $ServerExe")
    }
    if (-not $SkipTracks -and -not (Test-Command 'cargo')) {
        $problems.Add('cargo is not on PATH and the track bake needs it; install Rust or pass -SkipTracks')
    }
    if (-not $SkipTracks -and -not (Test-Command 'python')) {
        $problems.Add('python is not on PATH and the track previews need it; install it or pass -SkipTracks')
    }

    # The tracks find the kit by path when the game builds them; a skipped
    # import has to find it already there, or every barrier and stand ships
    # as a generated box.
    if ($SkipProps) {
        $imported = @(Get-ChildItem $PropsDir -Filter 'SM_*.uasset' -Recurse -File -ErrorAction SilentlyContinue)
        if ($imported.Count -eq 0) {
            $problems.Add("-SkipProps, but no prop meshes have been imported under $PropsDir")
        }
    }
    elseif (-not (Test-Path $PropsSrcDir)) {
        $problems.Add("no prop kit at $PropsSrcDir; pass -SkipProps to build without it")
    }

    # A circuit with no export races in an empty world, so a skipped bake
    # has to prove the exports and the materials are already there.
    if ($SkipTracks -and $tracks.Count -gt 0) {
        $missing = @(Get-MissingExports)
        if ($missing.Count -gt 0) {
            $problems.Add("-SkipTracks, but these tracks have no export under ${ExportDir}: $($missing -join ', ')")
        }
        if (-not (Test-Path (Join-Path $MaterialsDir 'M_ApexTrackBase.uasset'))) {
            $problems.Add("-SkipTracks, but the track materials were never baked ($MaterialsDir); run -run=ApexMaterialBake")
        }
        if (-not (Test-Path (Join-Path $CarMaterialsDir 'M_ApexCarOpaque.uasset'))) {
            $problems.Add("-SkipTracks, but the car materials were never baked ($CarMaterialsDir); run -run=ApexMaterialBake")
        }
    }

    if ($problems.Count -gt 0) {
        $lines = ($problems | ForEach-Object { "  - $_" }) -join [Environment]::NewLine
        throw ("cannot build a release package:" + [Environment]::NewLine + $lines)
    }

    if ($Starter) { Write-Detail "the starter set ($($Starter.Path))" }
    Write-Detail "$($cars.Count) car(s) in $CarsDir"
    Write-Detail "$($tracks.Count) track(s) in $(Get-TrackFolderText)"
    if ($Starter -and -not $NoContentPack) {
        Write-Detail "$(@(Get-PackCarFiles).Count) car(s) and $(@(Get-PackTrackFiles).Count) track(s) for the content pack"
    }
}

function Get-ProjectVersion {
    $ini = Join-Path $RepoRoot 'game-unreal\Config\DefaultGame.ini'
    if (Test-Path $ini) {
        $match = Select-String -LiteralPath $ini -Pattern '^\s*ProjectVersion\s*=\s*(.+?)\s*$' |
            Select-Object -First 1
        if ($match) { return $match.Matches[0].Groups[1].Value }
    }
    return '0.0.0'
}

function Get-GitCommit {
    if (-not (Test-Command 'git')) { return 'unknown' }
    $sha = & git -C $RepoRoot rev-parse --short HEAD 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $sha) { return 'unknown' }
    if (& git -C $RepoRoot status --porcelain 2>$null) { return "$sha-dirty" }
    return $sha
}

# One track's server files (the YAML, its sidecars, the guide's inputs) into
# $Destination. Returns the sidecars it did not have: ground, curbs, walls,
# road.
function Copy-ServerTrack {
    param([IO.FileInfo]$Track, [string]$Destination)
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    Copy-Item -LiteralPath $Track.FullName -Destination $Destination -Force
    $missing = [Collections.Generic.List[string]]::new()
    foreach ($sidecar in 'ground', 'curbs', 'walls', 'road') {
        $file = Join-Path $Track.DirectoryName "$($Track.BaseName).$sidecar.msgpack"
        if (Test-Path -LiteralPath $file) {
            Copy-Item -LiteralPath $file -Destination $Destination -Force
        } else {
            $missing.Add($sidecar)
        }
    }
    # The pit lane and its boxes: a circuit without one (the Nordschleife)
    # simply has no pit stops, so its absence is no error. Then what a track
    # guide reads beside the YAML (corner notes, the dossier's corner names):
    # the game makes a missing or stale guide from this folder, and it must
    # come out as the build's.
    foreach ($extra in '.pit.msgpack', '.guide.yml', '.layout.json') {
        $file = Join-Path $Track.DirectoryName ($Track.BaseName + $extra)
        if (Test-Path -LiteralPath $file) {
            Copy-Item -LiteralPath $file -Destination $Destination -Force
        }
    }
    return @($missing)
}

# What a track without each sidecar does, for the warning.
$SidecarConsequence = [ordered]@{
    ground = 'no ground heightfield for: {0} (run the track bake; off-track cars will sit at road height)'
    curbs  = 'no curb bands for: {0} (run the track bake; curbs will count as off track)'
    walls  = 'no walls for: {0} (run the track bake; cars will drive through the barriers)'
    road   = 'no road mesh for: {0} (run the track bake; a server on road_contact = mesh drives these on the centerline)'
}

function Write-MissingSidecars {
    param([hashtable]$Missing)
    foreach ($sidecar in $SidecarConsequence.Keys) {
        if ($Missing.ContainsKey($sidecar)) {
            Write-Warning ($SidecarConsequence[$sidecar] -f ($Missing[$sidecar] -join ', '))
        }
    }
}

# Server content: only what the server actually reads at startup. The .glb car
# models ship with the client (Game\Cars), the .ats sidecars belong
# to the track editor, and apexsim-content/build/tracks is intermediate bake output.
# The <Track>.ground.msgpack heightfield, <Track>.curbs.msgpack bands,
# <Track>.walls.msgpack barriers and <Track>.road.msgpack road mesh the bake
# writes next to each YAML are server input: without the first a car that
# leaves the asphalt stays at road height instead of following the ground the
# client draws, without the second the curbs count as off track, without the
# third nothing stops a car at the barriers, and without the fourth a server
# set to `road_contact = "mesh"` drives that circuit on the centerline.
function Copy-ServerContent {
    param([string]$Destination)

    $carsOut = Join-Path $Destination 'cars'
    foreach ($car in Get-CarFiles) {
        # The same folder it came from (cars\default\<car> or cars\custom\<car>).
        $target = Join-Path $carsOut (Get-ApexCarRelativeDir -CarsDir $CarsDir -CarDir $car.DirectoryName)
        New-Item -ItemType Directory -Path $target -Force | Out-Null
        Copy-Item -LiteralPath $car.FullName -Destination (Join-Path $target 'car.toml') -Force
    }

    $missing = @{}
    foreach ($track in Get-TrackFiles) {
        # The same folder it came from (tracks\default\<Stem> or tracks\custom\<Stem>).
        $root = Split-Path -Leaf (Split-Path -Parent $track.DirectoryName)
        $tracksOut = Join-Path $Destination ("tracks\$root\" + $track.BaseName)
        foreach ($sidecar in @(Copy-ServerTrack -Track $track -Destination $tracksOut)) {
            if (-not $missing.ContainsKey($sidecar)) { $missing[$sidecar] = [Collections.Generic.List[string]]::new() }
            $missing[$sidecar].Add($track.BaseName)
        }
    }
    Write-MissingSidecars $missing
}

# The content pack: the pack's cars and circuits laid out as a loose pack
# (apexsim-content/docs/packs.md) in a staging folder, then zipped. A car is
# cars\<folder>\ as Game\Cars ships one; a circuit tracks\<Stem>\ with the
# server's files, its export and preview in tracks\<Stem>\game\. The class
# wheels the pack's cars name go into $WheelsOut, since a pack carries none.
# Returns the number of cars and tracks packed.
function New-ContentPack {
    param([string]$Path, [string]$WheelsOut)
    $stage = Join-Path ([IO.Path]::GetFullPath($OutputDirectory)) "$PackageName.content"
    if (Test-Path $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    $wheels = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $cars = @(Get-PackCarFiles)
    foreach ($toml in $cars) {
        $target = Join-Path $stage "cars\$($toml.Directory.Name)"
        foreach ($wheel in @(Copy-ApexCarFolder -TomlPath $toml.FullName -Target $target)) { [void]$wheels.Add($wheel) }
    }
    Copy-ApexClassWheels -WheelsDir $WheelsDir -WheelsOut $WheelsOut -Wheels @($wheels)
    $tracks = @(Get-PackTrackFiles)
    $missing = @{}
    $noPreview = [Collections.Generic.List[string]]::new()
    foreach ($track in $tracks) {
        $out = Join-Path $stage "tracks\$($track.BaseName)"
        foreach ($sidecar in @(Copy-ServerTrack -Track $track -Destination $out)) {
            if (-not $missing.ContainsKey($sidecar)) { $missing[$sidecar] = [Collections.Generic.List[string]]::new() }
            $missing[$sidecar].Add($track.BaseName)
        }
        if (-not (Copy-TrackExport -Stem $track.BaseName -Destination (Join-Path $out 'game'))) { $noPreview.Add($track.BaseName) }
    }
    Write-MissingSidecars $missing
    if ($noPreview.Count -gt 0) {
        Write-Warning ("no preview for: {0} (run build_track_catalog.py; the picker shows placeholder art)" -f ($noPreview -join ', '))
    }

    New-Item -ItemType Directory -Path (Split-Path -Parent $Path) -Force | Out-Null
    if (Test-Path $Path) { Remove-Item -LiteralPath $Path -Force }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory(
        $stage, $Path, [IO.Compression.CompressionLevel]::Optimal, $false)
    Remove-Item -LiteralPath $stage -Recurse -Force
    return [pscustomobject]@{ Cars = $cars.Count; Tracks = $tracks.Count }
}

$stopwatch = [Diagnostics.Stopwatch]::StartNew()

Write-Step 'Preflight'
Invoke-Preflight

if (-not $Version) { $Version = Get-ProjectVersion }
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $RepoRoot 'artifacts\release' }

$PackageName = "ApexSim-$Version-Win64"
$ZipName     = "apexsim-$Version.zip"
$PackName    = "apexsim-content-$Version.acp"
$ReleaseDir  = [IO.Path]::GetFullPath((Join-Path $OutputDirectory $PackageName))
$GameDir     = Join-Path $ReleaseDir 'Game'
$ServerDir   = Join-Path $ReleaseDir 'Server'
$Commit      = Get-GitCommit

Write-Detail "version $Version ($Commit), client configuration $Configuration"

# Stamp the version on every executable: the server and replay tool read
# APEXSIM_VERSION in server\build.rs, the launcher in launcher\build.bat, and
# the client reads ProjectVersion from DefaultGame.ini.
if ($Version -notmatch '^\d+\.\d+\.\d+') {
    throw "version '$Version' must start with major.minor.patch (e.g. 0.3.3)"
}
$VersionParts = $Version -split '[.\-+]' | Select-Object -First 3
$env:APEXSIM_VERSION = $Version
$env:APEXSIM_VERSION_NUM = ($VersionParts -join ',') + ',0'
$ProjectIni = Join-Path $RepoRoot 'game-unreal\Config\DefaultGame.ini'
if ((Test-Path $ProjectIni) -and (Get-ProjectVersion) -ne $Version) {
    Write-Detail "setting ProjectVersion=$Version in DefaultGame.ini"
    $text = [IO.File]::ReadAllText($ProjectIni)
    $text = [regex]::Replace($text, '(?m)^(\s*ProjectVersion\s*=\s*).*?(\r?)$', "`${1}$Version`$2")
    [IO.File]::WriteAllText($ProjectIni, $text, (New-Object Text.UTF8Encoding($false)))
}
Write-Detail "package $ReleaseDir"

if ($SkipClient -and
    -not (Test-Path (Join-Path $GameDir 'ApexSim.exe')) -and
    -not (Test-Path (Join-Path $ClientArtifactDirectory 'ApexSim.exe'))) {
    throw ("-SkipClient, but there is no packaged client at " +
           "$(Join-Path $GameDir 'ApexSim.exe') or $(Join-Path $ClientArtifactDirectory 'ApexSim.exe')")
}

# --- server ----------------------------------------------------------------

if ($SkipServer) {
    Write-Step 'Skipping the server build; using the existing binary'
}
else {
    Write-Step 'Building the server (cargo build --release)'
    Invoke-Tool -Exe 'cargo' -What 'cargo build' `
        -Arguments @('build', '--release', '--manifest-path',
                     (Join-Path $RepoRoot 'server\server\Cargo.toml'))
}
if (-not (Test-Path $ServerExe)) {
    throw "the server build did not produce $ServerExe"
}
# The same cargo build makes the render tool, which ships beside the server
# so a modder can render a showcase of a custom track or class.
if (-not (Test-Path $ReplayExe)) {
    throw "the server build did not produce $ReplayExe (cargo build --release --bin apexsim-replay)"
}

# --- launcher --------------------------------------------------------------

if ($SkipLauncher) {
    Write-Step 'Skipping the launcher build; using the existing binary'
}
else {
    Write-Step 'Building the launcher (launcher\build.bat)'
    # build.bat finds MSVC by itself; it is a batch file, so go through cmd.
    Invoke-Tool -Exe 'cmd.exe' -What 'launcher build' -WorkingDir $LauncherDir `
        -Arguments @('/c', (Join-Path $LauncherDir 'build.bat'))
}
if (-not (Test-Path $LauncherExe)) {
    throw "the launcher build did not produce $LauncherExe"
}

# --- props -----------------------------------------------------------------

if ($SkipProps) {
    Write-Step 'Skipping the prop import; using the kit already imported'
}
else {
    Write-Step 'Importing the prop kit into /Game/Props'
    $engine = Resolve-ApexEngineRoot -Uproject $Uproject -Explicit $EngineRoot `
        -Requires 'Engine\Binaries\Win64\UnrealEditor-Cmd.exe'
    if ($BuildEditor) {
        # The commandlet has to match the source; the track step's own
        # build then finds the target up to date.
        Invoke-Tool -Exe (Join-Path $engine 'Engine\Build\BatchFiles\Build.bat') -What 'build' `
            -Arguments @('ApexSimEditor', 'Win64', 'Development', "-Project=$Uproject", '-WaitMutex')
    }
    Invoke-Tool -Exe (Join-Path $engine 'Engine\Binaries\Win64\UnrealEditor-Cmd.exe') `
        -What 'ApexPropImport' `
        -Arguments @($Uproject, '-run=ApexPropImport', '-all', '-unattended',
                     '-nopause', '-nosplash', '-stdout', '-utf8output')
    $imported = @(Get-ChildItem $PropsDir -Filter 'SM_*.uasset' -Recurse -File -ErrorAction SilentlyContinue)
    if ($imported.Count -eq 0) {
        throw "the prop import left nothing under $PropsDir"
    }
}

# --- tracks ----------------------------------------------------------------

# Every circuit ships as data the game builds when it is raced: the export
# (manifest + mesh blob) and its catalog preview, copied into Game\Tracks at
# assembly. The only track content that is cooked is the parent materials
# under /Game/Materials/Track, which the pipeline's last stage bakes.
if ($SkipTracks) {
    Write-Step 'Skipping the track bake; using the exports already there'
}
else {
    Write-Step 'Baking the shipped circuits for the game to build at runtime'
    $trackArgs = @{ Release = $true }
    if ($BuildEditor) { $trackArgs.Build = $true }
    if ($EngineRoot)  { $trackArgs.EngineRoot = $EngineRoot }
    # A starter package bakes its own circuits and the pack's, not custom\.
    if ($Starter) {
        $trackArgs.Track = @(@(Get-TrackFiles) + @(Get-PackTrackFiles) | ForEach-Object { $_.BaseName })
    }
    & (Join-Path $PSScriptRoot 'build_track_levels.ps1') @trackArgs
}
$missing = @(Get-MissingExports)
if ($missing.Count -gt 0) {
    throw "these circuits have no export, so they would race in an empty world: $($missing -join ', ')"
}
if (-not (Test-Path (Join-Path $MaterialsDir 'M_ApexTrackBase.uasset'))) {
    throw "no track materials under $MaterialsDir; run -run=ApexMaterialBake (build_track_levels.ps1 does)"
}
# The same bake makes the cars' parents; without them every car draws in flat colours.
if (-not (Test-Path (Join-Path $CarMaterialsDir 'M_ApexCarOpaque.uasset'))) {
    throw "no car materials under $CarMaterialsDir; run -run=ApexMaterialBake (build_track_levels.ps1 does)"
}

# --- client ----------------------------------------------------------------

if ($SkipClient) {
    if (Test-Path (Join-Path $GameDir 'ApexSim.exe')) {
        Write-Step 'Skipping the client package; using the build already staged'
    }
    else {
        Write-Step 'Skipping the client package; copying the standalone build artifact'
        Write-Detail "source: $ClientArtifactDirectory"
        if (Test-Path $GameDir) { Remove-Item -LiteralPath $GameDir -Recurse -Force }
        New-Item -ItemType Directory -Path $ReleaseDir -Force | Out-Null
        Copy-Item -LiteralPath $ClientArtifactDirectory -Destination $GameDir -Recurse -Force
    }
}
else {
    Write-Step "Packaging the client ($Configuration, Win64)"

    # BuildCookRun archives into <archivedirectory>\Windows. Point it straight
    # at the release folder and rename afterwards: a 1.8 GB copy is not worth
    # paying for, and a same-volume rename is free.
    $staged = Join-Path $ReleaseDir 'Windows'
    foreach ($stale in @($staged, $GameDir)) {
        if (Test-Path $stale) {
            Write-Detail "removing $stale"
            Remove-Item -LiteralPath $stale -Recurse -Force
        }
    }
    New-Item -ItemType Directory -Path $ReleaseDir -Force | Out-Null

    # The release copies the tracks and cars itself, at assembly, with the checks it wants.
    $clientArgs = @{ Configuration = $Configuration; OutputDirectory = $ReleaseDir; SkipTracks = $true; SkipCars = $true }
    if ($EngineRoot) { $clientArgs.EngineRoot = $EngineRoot }
    & (Join-Path $PSScriptRoot 'build_game_standalone.ps1') @clientArgs

    if (-not (Test-Path (Join-Path $staged 'ApexSim.exe'))) {
        throw "expected the packaged client at $(Join-Path $staged 'ApexSim.exe')"
    }
    Rename-Item -LiteralPath $staged -NewName 'Game'
}

# --- assemble --------------------------------------------------------------

Write-Step "Assembling $PackageName"

if (Test-Path $ServerDir) { Remove-Item -LiteralPath $ServerDir -Recurse -Force }
New-Item -ItemType Directory -Path $ServerDir -Force | Out-Null

Copy-Item -LiteralPath $ServerExe -Destination $ServerDir -Force
Copy-Item -LiteralPath $ReplayExe -Destination $ServerDir -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'server.toml') -Destination $ServerDir -Force
# How to start the server by hand: its options and environment overrides.
Copy-Item -LiteralPath (Join-Path $RepoRoot 'server\server\CMDLINE.md') -Destination (Join-Path $ServerDir 'server.md') -Force
Copy-ServerContent -Destination (Join-Path $ServerDir 'content')
# The list both sides render the menu's AI races from (showcases,
# docs/game/spectator.md): the game into Saved\ApexSim\Showcases on
# Server\content's tracks and cars, the server into its [showcase] dir at
# startup. Neither ships a rendered race, nor a track guide: the game makes
# a circuit's guide when it is first opened.
Copy-Item -LiteralPath (Join-Path $RepoRoot 'showcase.yml') -Destination $GameDir -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'showcase.yml') -Destination $ServerDir -Force
Copy-RuntimeTracks -Destination (Join-Path $GameDir 'Tracks')
$runtimeTrackCount = @(Get-ChildItem (Join-Path $GameDir 'Tracks') -Filter '*.uescene.json' -File).Count
Write-Detail "$runtimeTrackCount track(s) in $(Join-Path $GameDir 'Tracks')"
$runtimeCarCount = Copy-ApexRuntimeCars -CarsDir $CarsDir -WheelsDir $WheelsDir -Destination $GameDir `
    -DefaultOnly:(-not $IncludeCustomCars) -Only $StarterCars
Write-Detail "$runtimeCarCount car(s) in $(Join-Path $GameDir 'Cars')"
# The pictures a driver profile picks from (UApexPortraitSubsystem reads
# Drivers\portraits beside the game).
$PortraitsDir = Join-Path $GameDir 'Drivers\portraits'
New-Item -ItemType Directory -Force -Path $PortraitsDir | Out-Null
Copy-Item -Path (Join-Path $ContentRoot 'drivers\portraits\face_*.png') -Destination $PortraitsDir -Force
Write-Detail "$(@(Get-ChildItem $PortraitsDir -Filter 'face_*.png').Count) driver picture(s) in $PortraitsDir"
# The radio's voice lines (UApexRadioSubsystem reads Audio\radio beside the
# game; apexsim-content/tools/generators/radio renders them).
$RadioDir = Join-Path $GameDir 'Audio\radio'
New-Item -ItemType Directory -Force -Path $RadioDir | Out-Null
Copy-Item -Path (Join-Path $ContentRoot 'audio\radio\*.wav') -Destination $RadioDir -Force
Write-Detail "$(@(Get-ChildItem $RadioDir -Filter '*.wav').Count) radio line(s) in $RadioDir"
# The default content the starter set leaves out, for the launcher's
# Manage content > Install pack... (none with -AllContent). It goes beside
# the package folder, not in it: the zip stays small and the pack is its own
# download. An older run's content\ folder inside the package goes.
$OldContentPackDir = Join-Path $ReleaseDir 'content'
if (Test-Path $OldContentPackDir) { Remove-Item -LiteralPath $OldContentPackDir -Recurse -Force }
$PackPath = Join-Path ([IO.Path]::GetFullPath($OutputDirectory)) $PackName
if (Test-Path $PackPath) { Remove-Item -LiteralPath $PackPath -Force }
$packed = $null
if ($Starter -and (@(Get-PackCarFiles).Count + @(Get-PackTrackFiles).Count) -gt 0) {
    Write-Detail "packing the rest of the default content into $PackName"
    $packed = New-ContentPack -Path $PackPath -WheelsOut (Join-Path $GameDir 'Wheels')
    Write-Detail ('{0} car(s), {1} track(s) in {2} ({3})' -f `
        $packed.Cars, $packed.Tracks, $PackName, (Format-Size (Get-Item $PackPath).Length))
}
# LICENSE sits at the root above the code and content roots.
$License = Join-Path $RepoRoot 'LICENSE'
if (-not (Test-Path -LiteralPath $License)) { $License = Join-Path $RepoRoot '..\LICENSE' }
Copy-Item -LiteralPath $License -Destination $ReleaseDir -Force
# The launcher finds Game\ApexSim.exe and Server\ beside itself, so it lives at the root.
Copy-Item -LiteralPath $LauncherExe -Destination (Join-Path $ReleaseDir 'launcher.exe') -Force

# The Assetto Corsa importers are Python: the launcher's Manage content > Import
# runs them from Tools\importer in a venv it sets up on first use (it checks for
# Python 3.11+ and says what to install when there is none).
$ImporterDir = Join-Path $ReleaseDir 'Tools\importer'
New-Item -ItemType Directory -Force -Path $ImporterDir | Out-Null
# dem_fetch.py (and the osm_layout.py it imports) give a geotagged track its height.
foreach ($f in 'ac_import.py', 'ac_car_import.py', 'track_dirs.py', 'generate_track_previews.py', 'dem_fetch.py',
             'osm_layout.py', 'importer-requirements.txt') {
    Copy-Item -LiteralPath (Join-Path $ToolsDir $f) -Destination $ImporterDir -Force
}
# The car importer finds each body's damage parts with the shipped cars' tool
# (apexsim-content/tools/generators/cars/damage_parts.py in a checkout); the
# package keeps it at content\cars\damage_parts.py, its other lookup.
$PartsDir = Join-Path $ImporterDir 'content\cars'
New-Item -ItemType Directory -Force -Path $PartsDir | Out-Null
Copy-Item -LiteralPath (Join-Path $ToolsDir 'generators\cars\damage_parts.py') -Destination $PartsDir -Force
foreach ($pkg in 'ac_import', 'ac_car_import') {
    $dest = Join-Path $ImporterDir $pkg
    Copy-Item -LiteralPath (Join-Path $ToolsDir $pkg) -Destination $dest -Recurse -Force
    # tests and bytecode are not the player's
    Get-ChildItem -LiteralPath $dest -Recurse -Force -Directory |
        Where-Object { $_.Name -in 'tests', '__pycache__' } | Remove-Item -Recurse -Force
}
# The importers' packages as wheels for each Python the launcher accepts, so
# a PC with no internet can import too (the launcher installs from them
# first, PyPI after). A build without the network ships none, and says so.
$WheelsDir = Join-Path $ImporterDir 'wheels'
New-Item -ItemType Directory -Force -Path $WheelsDir | Out-Null
$requirements = Join-Path $ToolsDir 'importer-requirements.txt'
$wheelsOk = $true
# Not $version: PowerShell names ignore case, and $Version is the release's.
foreach ($pythonVersion in '3.11', '3.12', '3.13') {
    & python -m pip download --disable-pip-version-check -q -r $requirements -d $WheelsDir `
        --only-binary=:all: --platform win_amd64 --python-version $pythonVersion --implementation cp
    if ($LASTEXITCODE -ne 0) { $wheelsOk = $false }
}
if ($wheelsOk) {
    Write-Detail "Tools\importer\wheels: $((Get-ChildItem -LiteralPath $WheelsDir -Filter *.whl).Count) wheels for Python 3.11-3.13"
} else {
    Write-Warning 'Could not download the importer wheels: the launcher will fetch the packages from PyPI on first use'
}
Write-Detail 'Tools\importer copied'

# A sample rather than a live settings.yml: the client creates the real file on
# its first run, filled in for the display it actually finds, and shipping one
# would override that with a resolution guess that is wrong on most monitors.
# Keep this in step with ApexBootSettingsIo::Serialise, which writes the same
# shape from the game side.
$sampleSettings = @'
# ApexSim settings - sample.
#
# The game writes its own settings.yml next to ApexSim.exe the first time it
# runs, describing the display it finds there. This file is that same file with
# the shipped defaults, so you can see what is in it without starting the game.
#
# To use it, copy it over Game\settings.yml. The game rewrites that file
# whenever these settings are changed in Settings, so comments added to it will
# not survive; delete it to go back to the defaults.

display:
  # WIDTHxHEIGHT, e.g. 2560x1440. Ignored in borderless, which always
  # takes the size of the monitor it opens on.
  resolution: 1920x1080
  # fullscreen | borderless | windowed
  window_mode: fullscreen
  vsync: false
  # Frames per second, or 0 for uncapped.
  frame_limit: 144
  # 1 for one monitor, or 3 for a triple-monitor rig: the window then spans
  # the three monitors standing in a row and each shows its own view. The
  # rig's measurements are under Settings > Graphics > Screens.
  screens: 1
  # auto | dx12 | dx11: the DirectX the game renders with, read when it
  # starts. auto is DirectX 12 where the graphics card supports it. dx11
  # is for a card or driver that draws the scene wrongly under DirectX 12;
  # it looks plainer. -dx11 or -dx12 on the command line wins.
  graphics_api: auto

server:
  # The server the game connects to when it starts. 127.0.0.1 is a server
  # on this machine, such as the one the launcher starts for you.
  host: 127.0.0.1
  port: 4938
  # TLS on the connection: auto | on | off. auto tries TLS and falls back
  # to plaintext only when the server does not speak it; on never falls
  # back. Telemetry and input (UDP) are never encrypted.
  tls: auto
  # Check the server's certificate against the system's trusted roots and
  # the host name. false encrypts without checking: development only.
  tls_verify: true
  # Trust exactly this certificate instead (SHA-256, as the server's
  # operator gives it, or as the game logs it when it refuses one): how a
  # self-signed certificate is trusted. Empty: none. Cleared when host changes.
  tls_fingerprint:

telemetry_out:
  # A UDP packet of the car's motion, revs, pedals, tyres and session for
  # SimHub, motion rigs, shakers and dash apps (the layout is in the game's
  # docs: telemetry-output). 127.0.0.1 is an app on this machine.
  enabled: false
  host: 127.0.0.1
  port: 9996
  # Packets per second while driving, 1 to 400.
  rate_hz: 60

launcher:
  # false: launcher.exe starts the game straight away, without a server, and
  # shows no window. Run launcher.exe --show to bring the window back.
  show: true
'@
Write-TextFile (Join-Path $GameDir 'settings.sample.yml') $sampleSettings

$carCount   = @(Get-CarFiles).Count
$trackCount = @(Get-TrackFiles).Count

$packText = if ($packed) { "`n    $($PackName): $($packed.Tracks) more track(s), $($packed.Cars) more car(s), a separate download." } else { '' }
$packEntry = if ($packed) {
    "    $PackName`n" +
    "                       Not in here: a separate download beside this one,`n" +
    "                       with more cars and circuits. Use the launcher's`n" +
    "                       Manage content > Install pack... and pick that file:`n" +
    "                       they land in the custom folders.`n"
} else { '' }
$readme = @"
ApexSim $Version (Windows 64-bit)
Built from commit $Commit, client configuration $Configuration.

QUICK START

    Double-click launcher.exe, the launcher. Launch starts the game; its
    drop-down has "Launch with local server".
    In the menu, connect to 127.0.0.1:4938.

WHAT IS IN HERE

    launcher.exe       The launcher: checks the install, then Launch, Edit
                       configuration (network and graphics, written to
                       Game\settings.yml) and Manage content.
    Tools\importer\    Imports a car or track from your own Assetto Corsa
                       install. Use the launcher's Manage content > Import
                       from Assetto Corsa: it needs Python 3.11 or newer
                       (python.org) and sets up the rest itself on first use.
$packEntry    Game\              The ApexSim client. Run Game\ApexSim.exe to play
                       against a server someone else is hosting.
    Game\Tracks\       The circuits, as the data the game builds them from
                       when it is raced. A new circuit is its .uescene.json,
                       .uemesh and .png here,
                       with its <Track>\ folder (the YAML and sidecars) in
                       Server\content\tracks\custom.
    Game\Cars\         The cars, as the car.toml and GLBs the game builds
                       it from; Game\Wheels\ holds the class wheels. A new
                       car is its folder in Game\Cars\custom, with the same
                       car.toml in Server\content\cars\custom.
    Game\Hud\          The race HUD, one folder per panel. Copy one from
                       Game\Hud\default into Game\Hud\custom to change it,
                       or add your own; the format is in the README there.
    Game\showcase.yml  The AI races the menu plays behind its screens. The
                       game races each one itself in the background the
                       first time (and again after a car or circuit
                       changes), into its Saved folder; so does the track
                       guide of a circuit the first time it is opened.
    Game\settings.yml  Resolution, window mode and the server to connect to.
                       Written on the first run; edit it in any text editor.
                       Game\settings.sample.yml is the same file with the
                       shipped defaults, to read before you have run anything.
    Server\            The authoritative simulation server, its server.toml
                       and the car and track data it reads at startup;
                       it races Server\showcase.yml into Server\showcase at
                       startup and streams those races to the menus of
                       connected players ([showcase] in server.toml).
                       Run Server\apexsim-server.exe on its own to host;
                       Server\server.md has its options.

SYSTEM REQUIREMENTS

    Windows 10 or 11, 64-bit (x64); Windows on Arm is not supported.
    A DirectX 12 GPU: a discrete graphics card is recommended. Integrated
    graphics may run on the Low preset (Settings > Graphics), which the game
    picks on its own for one, but this has not been tested.
    16 GB of RAM. A wheel, a gamepad or a keyboard.
    If the game draws wrongly, set the Graphics API to DirectX 11 in the
    launcher's Edit configuration.

SETTINGS

    The first run writes Game\settings.yml next to ApexSim.exe, holding the
    resolution, window mode, vsync, frame limit and the server to connect to.
    Game\settings.sample.yml is that file with the shipped defaults and a
    comment on every setting: read it now, or copy it over settings.yml to
    start from it.

    Point host at someone else's machine to join their game without going
    through the menu. The game rewrites settings.yml when you change any of
    these in Settings, so comments you add to it will not survive that; delete
    the file to go back to the defaults. Everything else - assists, quality,
    key bindings - lives in Settings inside the game.

HOSTING FOR OTHER PEOPLE

    Run Server\apexsim-server.exe and open these ports to your players:

        4938/tcp   login, lobby and session management
        4939/udp   telemetry out, player input in
        4940/tcp   health and Prometheus metrics (optional, keep it private)

    Players then connect to your machine's address on port 4938.

    Out of the box the server accepts any name (auth mode "dev") and does not
    require TLS, which suits a LAN or a private game among friends. For
    anything public, edit Server\server.toml: set require_tls = true with a
    certificate and key, switch [auth] to mode = "token", and remove
    allow_insecure_network = true from [auth].

    The game tries TLS on its own (settings.yml server.tls: auto). With a
    certificate from a public CA nothing more is needed. With a self-signed
    one, give your players its SHA-256 fingerprint, printed by
        openssl x509 -in server.crt -noout -fingerprint -sha256
    for their settings.yml (server.tls_fingerprint); the game also prints it
    in its log when it refuses the certificate. Telemetry and input (UDP)
    are not encrypted either way.

MODDING

    Server\content\cars\default\<car>\car.toml holds each car's physics, and
    Server\content\tracks\default\<track>\<track>.yaml the circuit centrelines. The server
    validates both at startup and is the authority on them, so edits change
    the simulation for everyone connected. A circuit's scenery is
    Game\Tracks\<Track>.uescene.json and .uemesh, which the game builds it
    from when it is raced: a new circuit is those two files and a .png in
    Game\Tracks, plus its .yaml here.

    A showcase of a custom track or class is a row in showcase.yml (in
    Server\ and in Game\): both sides race it on their next start.
    Server\apexsim-replay.exe renders one by hand:
        apexsim-replay.exe render --track content\tracks\custom\<Track>\<Track>.yaml
            --class GT3 --cars-dir content\cars --out showcase\<Track>.gt3.day.apxs
    run from the Server folder.

CONTENTS

    $trackCount track(s) ($runtimeTrackCount built by the game from Game\Tracks), $carCount car(s).$packText

Licensed under the terms in LICENSE.
"@
# UTF-8 without a BOM: Notepad and JSON parsers both prefer it, and PS 5.1's
# -Encoding utf8 always writes one.
Write-TextFile (Join-Path $ReleaseDir 'README.txt') $readme

# The binaries the launcher unblocks: a downloaded zip marks every extracted
# file, and SmartScreen stops the game or the server on it. Only what ships
# here is listed, so content the player adds later keeps its mark.
$binaries = Get-ChildItem -LiteralPath $ReleaseDir -Recurse -File |
    Where-Object { $_.Extension -in '.exe', '.dll' } |
    ForEach-Object { $_.FullName.Substring($ReleaseDir.Length).TrimStart('\') } |
    Sort-Object
Write-TextFile (Join-Path $ReleaseDir 'unblock.txt') (($binaries -join "`r`n") + "`r`n")
Write-Detail "$($binaries.Count) binaries listed in unblock.txt"

$manifest = [ordered]@{
    name          = 'ApexSim'
    version       = $Version
    commit        = $Commit
    platform      = 'Win64'
    configuration = $Configuration
    built_at      = (Get-Date).ToUniversalTime().ToString('o')
    contents      = [ordered]@{
        content      = $(if ($Starter) { 'starter' } else { 'all' })
        cars         = $carCount
        tracks       = $trackCount
        runtime_tracks = $runtimeTrackCount
        pack         = $(if ($packed) { [ordered]@{ file = $PackName; cars = $packed.Cars; tracks = $packed.Tracks } } else { $null })
        server       = (Split-Path -Leaf $ServerExe)
        render_tool  = (Split-Path -Leaf $ReplayExe)
        launcher     = 'launcher.exe'
    }
}
Write-TextFile (Join-Path $ReleaseDir 'release.json') ($manifest | ConvertTo-Json -Depth 4)

$size = (Get-ChildItem $ReleaseDir -Recurse -File | Measure-Object -Property Length -Sum).Sum
Write-Detail ('{0} car(s), {1} track(s), {2} on disk' -f `
    $carCount, $trackCount, (Format-Size $size))

# --- zip -------------------------------------------------------------------

$zipPath = $null
if (-not $NoZip) {
    Write-Step 'Compressing the package'
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zipPath = Join-Path ([IO.Path]::GetFullPath($OutputDirectory)) $ZipName
    if (Test-Path $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    Write-Detail 'this takes a few minutes for a package this size'
    [IO.Compression.ZipFile]::CreateFromDirectory(
        $ReleaseDir, $zipPath, [IO.Compression.CompressionLevel]::Optimal, $true)
}

$stopwatch.Stop()

Write-Step 'Done'
Write-Host "    Package: $ReleaseDir"
if ($zipPath) {
    Write-Host ('    Zip:     {0} ({1})' -f $zipPath, (Format-Size (Get-Item $zipPath).Length))
}
else {
    Write-Host '    Re-run without -NoZip to produce the archive to upload.'
}
if ($packed) {
    Write-Host ('    Pack:    {0} ({1})' -f $PackPath, (Format-Size (Get-Item $PackPath).Length))
}
Write-Host ('    Took {0:hh\:mm\:ss}' -f $stopwatch.Elapsed)
