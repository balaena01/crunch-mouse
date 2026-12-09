import Lake
open Lake DSL

package «crunch-mouse-kernel» where
  version := v!"0.1.0"

lean_lib CrunchMouseKernel where
  roots := #[`CrunchMouseKernel]

@[default_target]
lean_exe «crunch-mouse-kernel» where
  root := `Main
  moreLinkArgs :=
    if System.Platform.isWindows then
      #["-Wl,--no-insert-timestamp"]
    else
      #[]
