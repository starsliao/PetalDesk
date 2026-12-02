let keyboardModality = false;

if (typeof window !== "undefined") {
  window.addEventListener(
    "keydown",
    () => {
      keyboardModality = true;
    },
    true,
  );
  window.addEventListener(
    "pointerdown",
    () => {
      keyboardModality = false;
    },
    true,
  );
}

export const isKeyboardModality = () => keyboardModality;
