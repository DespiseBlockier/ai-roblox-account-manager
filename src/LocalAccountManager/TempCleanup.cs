using System.Diagnostics;
using System.IO;

namespace LocalAccountManager;

/// <summary>Removes files this app leaves in %TEMP% from earlier runs.</summary>
internal static class TempCleanup
{
    public static void Start() => Task.Run(() =>
    {
        try { TemporaryLivePlayer.RemoveAbandonedFolders(); } catch { /* Best effort; retried on the next launch. */ }
        try { RemoveOldBundleExtractions(); } catch { /* Best effort; retried on the next launch. */ }
    });

    /// <summary>
    /// The single-file EXE unpacks its native DLLs to %TEMP%\.net\&lt;app&gt;\&lt;bundle id&gt;. Every release has a
    /// new bundle id, and .NET never removes the old folders, so each update used to leave another copy behind.
    /// </summary>
    internal static void RemoveOldBundleExtractions()
    {
        string? current = CurrentExtractionFolder();
        if (current is null) return;
        var appFolder = Directory.GetParent(current);
        if (appFolder is null) return;

        foreach (var folder in appFolder.EnumerateDirectories())
        {
            try
            {
                if (folder.FullName.Equals(current, StringComparison.OrdinalIgnoreCase)) continue;
                if ((folder.Attributes & FileAttributes.ReparsePoint) != 0) continue;
                var claimed = folder;
                if (!folder.Name.StartsWith("old-", StringComparison.Ordinal))
                {
                    // A running copy of another version keeps its DLLs loaded, and Windows then refuses the rename.
                    claimed = new DirectoryInfo(Path.Combine(appFolder.FullName, "old-" + Guid.NewGuid().ToString("N")));
                    folder.MoveTo(claimed.FullName);
                }
                claimed.Delete(recursive: true);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException) { }
        }
    }

    private static string? CurrentExtractionFolder()
    {
        string? exe = Environment.ProcessPath;
        if (string.IsNullOrEmpty(exe)) return null;
        string? configured = Environment.GetEnvironmentVariable("DOTNET_BUNDLE_EXTRACT_BASE_DIR");
        string baseDir = string.IsNullOrWhiteSpace(configured) ? Path.Combine(Path.GetTempPath(), ".net") : configured;
        string appRoot = Path.TrimEndingDirectorySeparator(Path.GetFullPath(Path.Combine(baseDir, Path.GetFileNameWithoutExtension(exe))));
        string prefix = appRoot + Path.DirectorySeparatorChar;

        // Only trust a folder that this process actually loaded a DLL from.
        using var self = Process.GetCurrentProcess();
        foreach (ProcessModule module in self.Modules)
        {
            string file = module.FileName;
            if (!file.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) continue;
            int end = file.IndexOf(Path.DirectorySeparatorChar, prefix.Length);
            if (end > prefix.Length) return file[..end];
        }
        return null;
    }
}
