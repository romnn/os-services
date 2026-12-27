// What check.sh needs a program for on Windows:
//
//   window.exe displays   says the name, the size and the place of each display
//   window.exe pointer    says where the pointer is
//   window.exe COLOR X Y WIDTH HEIGHT FILE
//
// The last fills a display with a window. It takes a left click, for which
// FILE.clicked appears, and then a line, for FILE.typed.
using System;
using System.Drawing;
using System.IO;
using System.Windows.Forms;

static class Program {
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
    string file = args[5], line = "";
    Form window = new Form {
      BackColor = Color.FromName(args[0]),
      FormBorderStyle = FormBorderStyle.None,
      StartPosition = FormStartPosition.Manual,
      Bounds = new Rectangle(int.Parse(args[1]), int.Parse(args[2]), int.Parse(args[3]), int.Parse(args[4])),
      TopMost = true,
    };
    window.Shown += (_, e) => File.WriteAllText(file + ".window", "");
    window.MouseDown += (_, e) => {
      if (e.Button == MouseButtons.Left) File.WriteAllText(file + ".clicked", "");
    };
    window.KeyPress += (_, e) => {
      if (e.KeyChar == '\r') File.WriteAllText(file + ".typed", line + "\n");
      else line += e.KeyChar;
    };
    Application.Run(window);
  }
}
