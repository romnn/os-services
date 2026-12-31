// What the stand-in needs a program for on Windows:
//
//   window.exe displays   says the name, the size and the place of each display
//   window.exe pointer    says where the pointer is
//   window.exe copy TEXT  sets the clipboard
//   window.exe paste      says the text in the clipboard
//   window.exe desktop FILE   saves a picture of the desktop, and says which
//                             windows are open, from the top down
//   window.exe COLOR NEXT X Y WIDTH HEIGHT FILE
//
// The last fills a display with a window. The window takes a left click, for
// which FILE.clicked appears, and then a line, for FILE.typed, and changes its
// color to the next one. FILE.window gets a line whenever this changes: "ready for
// click" while no other window is over it at 81 points of the display, "ready for
// click type" while it also has the keyboard, or else which window is over it.
using System;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Windows.Forms;

static class Program {
  [DllImport("user32")] static extern bool SetForegroundWindow(IntPtr window);
  [DllImport("user32")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32")] static extern IntPtr WindowFromPoint(Point point);
  [DllImport("user32")] static extern IntPtr GetAncestor(IntPtr window, uint which);
  [DllImport("user32")] static extern bool IsWindowVisible(IntPtr window);
  [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr window, out int process);
  [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr window, StringBuilder name, int size);
  [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr window, StringBuilder title, int size);
  [DllImport("user32")] static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, IntPtr kind, IntPtr title);
  [DllImport("dwmapi")] static extern int DwmGetWindowAttribute(IntPtr window, int which, out int value, int size);

  // The clipboard needs such a thread.
  [STAThread]
  static void Main(string[] args) {
    if (args[0] == "displays") {
      foreach (Screen screen in Screen.AllScreens) {
        Rectangle at = screen.Bounds;
        Console.Write("{0} {1} {2} {3} {4}\n", screen.DeviceName, at.Width, at.Height, at.X, at.Y);
      }
      return;
    }
    if (args[0] == "pointer") {
      Console.Write("{0} {1}\n", Cursor.Position.X, Cursor.Position.Y);
      return;
    }
    if (args[0] == "copy") {
      Clipboard.SetText(args[1]);
      return;
    }
    if (args[0] == "paste") {
      Console.Write(Clipboard.GetText());
      return;
    }
    if (args[0] == "desktop") {
      Rectangle all = SystemInformation.VirtualScreen;
      using (Bitmap picture = new Bitmap(all.Width, all.Height)) {
        using (Graphics to = Graphics.FromImage(picture)) to.CopyFromScreen(all.Location, Point.Empty, all.Size);
        picture.Save(args[1], ImageFormat.Png);
      }
      // EnumWindows would leave out a notification.
      const int cloaked = 14;
      for (IntPtr open = IntPtr.Zero; (open = FindWindowEx(IntPtr.Zero, open, IntPtr.Zero, IntPtr.Zero)) != IntPtr.Zero;) {
        int hidden;
        DwmGetWindowAttribute(open, cloaked, out hidden, sizeof(int));
        if (IsWindowVisible(open) && hidden == 0) Console.Write(Describe(open) + "\n");
      }
      return;
    }
    Rectangle display = new Rectangle(int.Parse(args[2]), int.Parse(args[3]), int.Parse(args[4]), int.Parse(args[5]));
    string file = args[6], line = "";
    Form window = new Form {
      BackColor = ColorTranslator.FromHtml(args[0]),
      FormBorderStyle = FormBorderStyle.None,
      StartPosition = FormStartPosition.Manual,
      Bounds = display,
      TopMost = true,
    };
    window.MouseDown += (_, e) => {
      if (e.Button == MouseButtons.Left) File.WriteAllText(file + ".clicked", "");
    };
    window.KeyPress += (_, e) => {
      if (e.KeyChar != '\r') { line += e.KeyChar; return; }
      File.WriteAllText(file + ".typed", line + "\n");
      window.BackColor = ColorTranslator.FromHtml(args[1]);
    };
    string state = "";
    Timer timer = new Timer { Interval = 50, Enabled = true };
    timer.Tick += (_, e) => {
      IntPtr top = Topmost(window, display);
      bool focused = GetForegroundWindow() == window.Handle;
      string now = top != window.Handle ? "covered by " + Describe(top) : focused ? "ready for click type" : "ready for click";
      if (now != state) File.AppendAllText(file + ".window", now + "\n");
      state = now;
      if (!focused) SetForegroundWindow(window.Handle);
    };
    Application.Run(window);
  }

  // The first other window at 9 by 9 points from edge to edge, or else the window.
  static IntPtr Topmost(Form window, Rectangle display) {
    for (int x = 0; x <= 8; x++)
      for (int y = 0; y <= 8; y++) {
        Point point = new Point(display.X + x * (display.Width - 1) / 8, display.Y + y * (display.Height - 1) / 8);
        IntPtr shown = WindowFromPoint(point);
        if (shown != window.Handle) return shown;
      }
    return window.Handle;
  }

  static string Describe(IntPtr window) {
    const int root = 2;
    window = GetAncestor(window, root);
    StringBuilder kind = new StringBuilder(256), title = new StringBuilder(256);
    GetClassName(window, kind, kind.Capacity);
    GetWindowText(window, title, title.Capacity);
    int id;
    GetWindowThreadProcessId(window, out id);
    // GetProcessById would throw where the program has just ended.
    string program = "a program that ended";
    foreach (Process running in Process.GetProcesses())
      if (running.Id == id) program = running.ProcessName;
    return string.Format("{0}{1} \"{2}\" of {3}", GetForegroundWindow() == window ? "(has the keyboard) " : "",
      kind, title, program);
  }
}
