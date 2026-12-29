import fs from "node:fs";
import path from "node:path";
import { syncBuiltinESMExports } from "node:module";

const { stat, symlink } = fs.promises;

fs.promises.symlink = async (source, target, type) => {
  try {
    await symlink(source, target, type);
  } catch (error) {
    const isFolder = error.code === "EPERM" && path.isAbsolute(String(source)) && (await stat(source).catch(() => null))?.isDirectory();
    if (!isFolder) throw error;
    await symlink(source, target, "junction");
  }
};
syncBuiltinESMExports();
