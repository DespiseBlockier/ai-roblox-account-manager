using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;

namespace LocalAccountManager;

internal sealed class TemporaryLivePlayer
{
    private const string FolderPrefix = "ram-live-player-";
    // Held open while this session owns a folder. Windows refuses to rename a folder that holds an open
    // file or a running EXE, which is how the startup sweep tells abandoned folders from ones in use.
    private const string LockName = ".ram-in-use";
    private readonly List<DirectoryInfo> ownedFolders = [];
    private readonly Dictionary<string, FileStream> locks = new(StringComparer.OrdinalIgnoreCase);
    private readonly List<Process> players = [];
    private DirectoryInfo? installed;

    public async Task<string> Install(IProgress<string> progress, CancellationToken cancel)
    {
        var folder = Directory.CreateTempSubdirectory(FolderPrefix);
        ownedFolders.Add(folder);
        try
        {
            locks[folder.FullName] = new FileStream(Path.Combine(folder.FullName, LockName), FileMode.CreateNew, FileAccess.Write, FileShare.None);
            var version = await LivePlayerDownload.Install(folder.FullName, progress, cancel);
            cancel.ThrowIfCancellationRequested();
            installed = folder;
            return version;
        }
        catch
        {
            ReleaseLock(folder);
            if (TryRemove(folder)) ownedFolders.Remove(folder);
            throw;
        }
    }

    public void Launch(string uri)
    {
        if (installed is null) { Security.LaunchRoblox(uri); return; }
        if (!Security.IsPlayerLaunchUri(uri)) throw new UserError("Blocked an invalid Roblox launch request.");

        var start = new ProcessStartInfo
        {
            FileName = Path.Combine(installed.FullName, LivePlayerDownload.ExecutableName),
            WorkingDirectory = installed.FullName,
            UseShellExecute = false
        };
        start.ArgumentList.Add(uri);
        try
        {
            var player = Process.Start(start) ?? throw new InvalidOperationException();
            players.Add(player);
        }
        catch (Exception ex) when (ex is Win32Exception or InvalidOperationException)
        {
            throw new UserError("Windows could not open the temporary LIVE player.");
        }
    }

    public void Remove()
    {
        foreach (var player in players)
        {
            if (player.HasExited) continue;
            try { player.CloseMainWindow(); }
            catch (Win32Exception) { /* The retained process handle is still available for shutdown. */ }
        }

        var grace = Stopwatch.StartNew();
        foreach (var player in players)
        {
            if (player.WaitForExit(Math.Max(0, 1200 - (int)grace.ElapsedMilliseconds))) continue;
            try { player.Kill(); }
            catch (InvalidOperationException) when (player.HasExited) { }
        }

        grace.Restart();
        foreach (var player in players)
        {
            if (!player.WaitForExit(Math.Max(0, 2000 - (int)grace.ElapsedMilliseconds)))
                throw new UserError("Close the temporary Roblox windows and try closing the manager again.");
        }
        foreach (var player in players) player.Dispose();
        players.Clear();
        installed = null;

        // Roblox starts helpers such as RobloxCrashHandler.exe from the same folder. They outlive the
        // player, keep its files locked, and used to leave the whole install behind in %TEMP%.
        foreach (var folder in ownedFolders) StopProcessesInside(folder);
        foreach (var folder in ownedFolders) ReleaseLock(folder);

        for (int attempt = 0; ownedFolders.Count > 0 && attempt < 5; attempt++)
        {
            ownedFolders.RemoveAll(TryRemove);
            if (ownedFolders.Count > 0) Thread.Sleep(150);
        }
        // Do not block closing. The folder is no longer locked, so the next launch removes what is left.
        ownedFolders.Clear();
    }

    /// <summary>Removes LIVE player folders that an earlier session left behind (crash, forced close, failed cleanup).</summary>
    public static void RemoveAbandonedFolders()
    {
        string temp = TempRoot();
        List<DirectoryInfo> candidates;
        try { candidates = new DirectoryInfo(temp).EnumerateDirectories(FolderPrefix + "*").ToList(); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { return; }

        foreach (var folder in candidates)
        {
            try
            {
                // Leave a folder alone while another manager may still be setting it up.
                if (DateTime.UtcNow - folder.CreationTimeUtc < TimeSpan.FromMinutes(2)) continue;
                if ((folder.Attributes & FileAttributes.ReparsePoint) != 0) continue;
                // A folder still in use (lock file open, or Roblox running from it) cannot be renamed.
                var claimed = new DirectoryInfo(Path.Combine(temp, FolderPrefix + "abandoned-" + Guid.NewGuid().ToString("N")));
                folder.MoveTo(claimed.FullName);
                TryRemove(claimed);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
        }
    }

    private void ReleaseLock(DirectoryInfo folder)
    {
        if (!locks.Remove(folder.FullName, out var stream)) return;
        stream.Dispose();
        try { File.Delete(Path.Combine(folder.FullName, LockName)); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
    }

    private static void StopProcessesInside(DirectoryInfo folder)
    {
        string prefix = Path.TrimEndingDirectorySeparator(folder.FullName) + Path.DirectorySeparatorChar;
        var stray = new List<Process>();
        foreach (var process in Process.GetProcesses())
        {
            string? image = ImagePath(process);
            if (image is not null && image.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) stray.Add(process);
            else process.Dispose();
        }
        foreach (var process in stray)
        {
            try { process.Kill(); }
            catch (Exception ex) when (ex is Win32Exception or InvalidOperationException) { }
        }
        foreach (var process in stray)
        {
            try { process.WaitForExit(2000); }
            catch (SystemException) { }
            process.Dispose();
        }
    }

    private static string? ImagePath(Process process)
    {
        IntPtr handle;
        try { handle = OpenProcess(QueryLimitedInformation, false, process.Id); }
        catch (InvalidOperationException) { return null; }
        if (handle == IntPtr.Zero) return null;
        try
        {
            var buffer = new char[32768];
            int size = buffer.Length;
            return QueryFullProcessImageName(handle, 0, buffer, ref size) ? new string(buffer, 0, size) : null;
        }
        finally { CloseHandle(handle); }
    }

    private static string TempRoot() => Path.TrimEndingDirectorySeparator(Path.GetFullPath(Path.GetTempPath()));

    private const int QueryLimitedInformation = 0x1000;
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenProcess(int access, bool inherit, int processId);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode, EntryPoint = "QueryFullProcessImageNameW")]
    private static extern bool QueryFullProcessImageName(IntPtr process, int flags, [Out] char[] path, ref int size);
    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);

    private static bool TryRemove(DirectoryInfo folder)
    {
        // Only delete a directory created for this session, directly inside the Windows temp folder.
        string temp = TempRoot();
        string? parent = folder.Parent?.FullName;
        if (!temp.Equals(parent, StringComparison.OrdinalIgnoreCase) || !folder.Name.StartsWith(FolderPrefix, StringComparison.Ordinal))
            return false;

        try
        {
            var attributes = File.GetAttributes(folder.FullName);
            if ((attributes & (FileAttributes.ReparsePoint | FileAttributes.Directory)) != FileAttributes.Directory) return false;
            folder.Delete(recursive: true);
            return true;
        }
        catch (DirectoryNotFoundException) { return true; }
        catch (FileNotFoundException) { return true; }
        catch (IOException) { return false; }
        catch (UnauthorizedAccessException) { return false; }
    }
}
