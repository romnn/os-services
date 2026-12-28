// Runs a program on a desktop of its own, and ends as the program does:
//
//   desktop.exe PROGRAM ARGUMENT...
//
// What the program starts is on that desktop too, and its input and its picture
// are those of the computer. A window that anything else opens, such as a page or
// a notification of Windows, is on the desktop of the user, and covers nothing here.
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

static class Program {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct Startup {
    public int Size;
    public string Reserved, Desktop, Title;
    public int X, Y, Width, Height, Columns, Rows, Fill, Flags;
    public short Show, MoreSize;
    public IntPtr More, Input, Output, Error;
  }

  [StructLayout(LayoutKind.Sequential)]
  struct Started {
    public IntPtr Process, Thread;
    public int ProcessId, ThreadId;
  }

  [DllImport("user32", CharSet = CharSet.Unicode, SetLastError = true)]
  static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr security);
  [DllImport("user32", SetLastError = true)] static extern IntPtr OpenInputDesktop(int flags, bool inherit, uint access);
  [DllImport("user32", SetLastError = true)] static extern bool SwitchDesktop(IntPtr desktop);
  [DllImport("kernel32", CharSet = CharSet.Unicode, SetLastError = true)]
  static extern bool CreateProcess(string program, StringBuilder line, IntPtr process, IntPtr thread, bool inherit,
    uint flags, IntPtr environment, string folder, ref Startup startup, out Started started);
  [DllImport("kernel32")] static extern IntPtr GetStdHandle(int which);
  [DllImport("kernel32")] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
  [DllImport("kernel32", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr process, out int code);

  static int Main(string[] args) {
    const uint switchDesktop = 0x100, all = 0x10000000, noWindow = 0x08000000, forever = 0xFFFFFFFF;
    const int useHandles = 0x100;
    IntPtr before = OpenInputDesktop(0, false, switchDesktop);
    Check(before != IntPtr.Zero);
    IntPtr own = CreateDesktop("standin", IntPtr.Zero, IntPtr.Zero, 0, all, IntPtr.Zero);
    Check(own != IntPtr.Zero);

    Startup startup = new Startup {
      Size = Marshal.SizeOf(typeof(Startup)),
      Desktop = "WinSta0\\standin",
      Flags = useHandles,
      Input = GetStdHandle(-10),
      Output = GetStdHandle(-11),
      Error = GetStdHandle(-12),
    };
    StringBuilder line = new StringBuilder("\"" + string.Join("\" \"", args) + "\"");
    Started started;
    Check(SwitchDesktop(own));
    try {
      // The console of this program is on the other desktop, so the new one gets its
      // own, without a window.
      Check(CreateProcess(null, line, IntPtr.Zero, IntPtr.Zero, true, noWindow, IntPtr.Zero, null, ref startup, out started));
      WaitForSingleObject(started.Process, forever);
      int code;
      Check(GetExitCodeProcess(started.Process, out code));
      return code;
    } finally {
      SwitchDesktop(before);
    }
  }

  static void Check(bool succeeded) {
    if (!succeeded) throw new Win32Exception();
  }
}
